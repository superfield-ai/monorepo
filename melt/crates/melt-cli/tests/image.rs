//! `melt image build`: reproducible, non-root, distroless output that `melt deploy` serves on the unprivileged
//! tier. `melt image extend`: empty points added to a base image melt did not build. Never skips.

#[path = "../../melt-runtime/tests/support/mod.rs"]
mod support;
/// The upstream TLS registry of the import tests.
#[allow(dead_code)]
#[path = "support_registry/mod.rs"]
mod support_registry;

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;

use support::*;
use support_registry::sha;

struct Dirs {
    dir: PathBuf,
}

impl Dirs {
    fn new(tag: &str) -> Dirs {
        let home = std::env::var_os("HOME").expect("HOME");
        let dir = PathBuf::from(home)
            .join("tmp")
            .join(format!("melt-image-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("cache")).unwrap();
        Dirs { dir }
    }

    fn deploy(&self, args: &[&str]) -> (i32, String, String) {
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

    fn assets(&self) -> PathBuf {
        let a = self.dir.join("web");
        fs::create_dir_all(a.join("css")).unwrap();
        fs::write(a.join("index.html"), "<h1>sample app</h1>").unwrap();
        fs::write(a.join("css/app.css"), "body{}").unwrap();
        a
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        self.deploy(&["stop"]);
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn build(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .arg("image")
        .arg("build")
        .args(args)
        .output()
        .unwrap();
    (
        out.status.code().unwrap(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn digest_of(stdout: &str) -> String {
    stdout
        .lines()
        .find_map(|l| l.strip_prefix("digest: "))
        .unwrap_or_else(|| panic!("no digest line in {stdout}"))
        .to_string()
}

fn path(p: &Path) -> &str {
    p.to_str().unwrap()
}

#[test]
fn same_inputs_give_the_same_digest_and_different_inputs_do_not() {
    let d = Dirs::new("repro");
    let assets = d.assets();
    let bin = hello_binary();
    let run = |out: &str, extra: &[&str]| {
        let out = d.dir.join(out);
        let mut args = vec![
            "--binary",
            path(bin),
            "--assets",
            path(&assets),
            "--out",
            path(&out),
        ];
        args.extend_from_slice(extra);
        let (code, so, se) = build(&args);
        assert_eq!(code, 0, "{so}{se}");
        digest_of(&so)
    };
    let a = run("a", &[]);
    // Let the clock move: nothing time-dependent may reach the output.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_eq!(a, run("b", &[]));
    assert_eq!(
        fs::read(d.dir.join("a/index.json")).unwrap(),
        fs::read(d.dir.join("b/index.json")).unwrap()
    );
    assert_ne!(a, run("c", &["--env", "HELLO_VERSION=2"]));
    assert_ne!(a, run("d", &["--user", "1001"]));
}

/// The layer blob of the layout's one image.
fn layer_blob(layout: &Path) -> PathBuf {
    let read = |p: PathBuf| -> serde_json::Value {
        serde_json::from_slice(&fs::read(p).unwrap()).unwrap()
    };
    let blob = |d: &serde_json::Value| {
        layout
            .join("blobs/sha256")
            .join(d.as_str().unwrap().strip_prefix("sha256:").unwrap())
    };
    let index = read(layout.join("index.json"));
    let manifest = read(blob(&index["manifests"][0]["digest"]));
    blob(&manifest["layers"][0]["digest"])
}

#[test]
fn long_asset_paths_build_reproducibly_and_list_in_full() {
    let d = Dirs::new("longpath");
    let assets = d.assets();
    // A 300-byte relative path: too long for a ustar header (255 bytes at most), every component well under the
    // file system's 255-byte name limit.
    let mut rel = String::from("docs");
    while rel.len() < 280 {
        rel.push_str("/Contratos-2.1-Parceria");
    }
    rel.truncate(280);
    let rel = format!("{rel}/{}.pdf", "x".repeat(300 - rel.len() - 5));
    assert_eq!(rel.len(), 300);
    let file = assets.join(&rel);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, b"%PDF-1.7 fixture").unwrap();

    let bin = hello_binary();
    let run = |out: &str| {
        let out = d.dir.join(out);
        let (code, so, se) = build(&[
            "--binary",
            path(bin),
            "--assets",
            path(&assets),
            "--out",
            path(&out),
        ]);
        assert_eq!(code, 0, "{so}{se}");
        digest_of(&so)
    };
    let a = run("a");
    // Let the clock move: nothing time-dependent may reach the output, the PAX headers included.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_eq!(a, run("b"));

    let listed = Command::new("tar")
        .arg("-tzf")
        .arg(layer_blob(&d.dir.join("a")))
        .output()
        .unwrap();
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let listed = String::from_utf8(listed.stdout).unwrap();
    let want = format!("app/web/{rel}");
    assert!(listed.lines().any(|l| l == want), "{want} not in\n{listed}");
}

#[test]
fn root_and_dynamic_binaries_are_refused() {
    let d = Dirs::new("refuse");
    let bin = hello_binary();
    let out = d.dir.join("out");
    for user in ["root", "0", "0:0", "1000:0"] {
        let (code, _, err) = build(&["--binary", path(bin), "--out", path(&out), "--user", user]);
        assert_eq!(code, 2, "{user}");
        assert!(err.contains("non-root"), "{user}: {err}");
    }
    assert!(!out.join("index.json").exists());
    // A shell script is not a static binary.
    let script = d.dir.join("run.sh");
    fs::write(&script, "#!/bin/sh\n").unwrap();
    let (code, _, err) = build(&["--binary", path(&script), "--out", path(&out)]);
    assert_eq!(code, 2);
    assert!(err.contains("ELF"), "{err}");
}

#[test]
fn a_built_image_deploys_by_digest_as_a_non_root_numeric_user_and_serves() {
    let d = Dirs::new("deploy");
    let layout = d.dir.join("layout");
    let assets = d.assets();
    let (code, so, se) = build(&[
        "--binary",
        path(hello_binary()),
        "--assets",
        path(&assets),
        "--out",
        path(&layout),
        "--user",
        "65532",
    ]);
    assert_eq!(code, 0, "{so}{se}");
    let digest = digest_of(&so);

    // The config names a numeric non-root user and no shell exists in the layer.
    let index: serde_json::Value =
        serde_json::from_slice(&fs::read(layout.join("index.json")).unwrap()).unwrap();
    assert_eq!(index["manifests"][0]["digest"], digest.as_str());
    let hex = digest.strip_prefix("sha256:").unwrap();
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(layout.join("blobs/sha256").join(hex)).unwrap()).unwrap();
    let cfg_hex = manifest["config"]["digest"]
        .as_str()
        .unwrap()
        .strip_prefix("sha256:")
        .unwrap();
    let cfg: serde_json::Value =
        serde_json::from_slice(&fs::read(layout.join("blobs/sha256").join(cfg_hex)).unwrap())
            .unwrap();
    assert_eq!(cfg["config"]["User"], "65532:65532");
    assert_eq!(cfg["config"]["Entrypoint"][0], "/app/hello");
    let layer_hex = manifest["layers"][0]["digest"]
        .as_str()
        .unwrap()
        .strip_prefix("sha256:")
        .unwrap()
        .to_string();
    let gz = fs::read(layout.join("blobs/sha256").join(layer_hex)).unwrap();
    let mut names = Vec::new();
    let mut ar = tar::Archive::new(flate2::read::GzDecoder::new(&gz[..]));
    for e in ar.entries().unwrap() {
        let e = e.unwrap();
        assert_eq!(e.header().uid().unwrap(), 0);
        assert_eq!(e.header().mtime().unwrap(), 0);
        names.push(e.path().unwrap().to_string_lossy().into_owned());
    }
    for want in [
        "app/hello",
        "app/web/index.html",
        "app/web/css/app.css",
        "etc/passwd",
    ] {
        assert!(names.iter().any(|n| n == want), "{want} in {names:?}");
    }
    assert!(!names.iter().any(|n| n.contains("bin/sh")), "{names:?}");

    // Deploy it by digest on the unprivileged tier, as the invoking (non-root) user.
    let port = TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let spec = format!(
        "release: r1\nruntime:\n  root: {root}\n  cgroup: /sys/fs/cgroup/melt\nservices:\n  - name: web\n    image: sample-app@{digest}\n    layout: {layout}\n    env: {{PORT: '{port}'}}\n    ports: [0]\n    health: {{kind: http, port: {port}, path: /healthz, deadline_secs: 20}}\n",
        root = d.dir.join("runtime").display(),
        layout = layout.display()
    );
    fs::write(d.dir.join("deploy.yaml"), spec).unwrap();
    let (code, out, err) = d.deploy(&[]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("launcher tier: unprivileged"), "{out}");
    assert!(out.contains("release r1 is running"), "{out}");
    let (code, out, err) = d.deploy(&["status"]);
    assert_eq!(code, 0, "{out}{err}");
    let line = out.lines().find(|l| l.starts_with("web ")).unwrap();
    assert!(line.contains("healthy"), "{out}");
}

#[test]
fn a_composed_image_runs_its_dynamic_child_on_the_unprivileged_tier() {
    let d = Dirs::new("compose-runtime");
    let source = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../melt-runtime/tests/fixtures/hello_service.rs");
    let child = d.dir.join("dynamic-helper");
    assert!(Command::new("rustc")
        .args([
            "--edition",
            "2021",
            "-C",
            "opt-level=1",
            "-C",
            "panic=abort",
            "-o"
        ])
        .arg(&child)
        .arg(source)
        .status()
        .unwrap()
        .success());
    let deps = Command::new("ldd").arg(&child).output().unwrap();
    assert!(deps.status.success());
    let triple = if cfg!(target_arch = "aarch64") {
        "aarch64-linux-gnu"
    } else {
        "x86_64-linux-gnu"
    };
    let mut entries = vec![file("bin/helper", &fs::read(&child).unwrap(), 0o755)];
    let mut seen = std::collections::HashSet::new();
    for line in String::from_utf8_lossy(&deps.stdout).lines() {
        let candidate = if let Some((_, rest)) = line.split_once("=>") {
            rest.split_whitespace().next()
        } else {
            line.split_whitespace().next()
        };
        if let Some(p) = candidate.filter(|p| p.starts_with('/')) {
            let name = Path::new(p).file_name().unwrap().to_str().unwrap();
            if seen.insert(name.to_owned()) {
                entries.push(file(
                    &format!("lib/{triple}/{name}"),
                    &fs::read(p).unwrap(),
                    0o755,
                ));
            }
        }
    }
    assert!(seen.contains("libc.so.6"), "libc fixture missing");
    assert!(
        seen.iter()
            .any(|name| name.starts_with("ld-linux") || name.starts_with("ld-musl")),
        "loader fixture missing"
    );
    let base = d.dir.join("runtime-base");
    let pinned = write_image(&base, &Image::new(vec![entries]))
        .digest
        .to_string();
    let layout = d.dir.join("composed");
    let (code, out, err) = build(&[
        "--binary",
        path(hello_binary()),
        "--base-layout",
        path(&base),
        "--base-digest",
        &pinned,
        "--out",
        path(&layout),
        "--env",
        "PATH=/bin",
    ]);
    assert_eq!(code, 0, "{out}{err}");
    let digest = digest_of(&out);
    let port = TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let spec = format!("release: r1\nruntime:\n  root: {root}\n  cgroup: /sys/fs/cgroup/melt\nservices:\n  - name: web\n    image: sample-app@{digest}\n    layout: {layout}\n    env: {{PORT: '{port}'}}\n    ports: [0]\n    health: {{kind: http, port: {port}, path: /healthz, deadline_secs: 20}}\n", root=d.dir.join("runtime").display(), layout=layout.display());
    fs::write(d.dir.join("deploy.yaml"), spec).unwrap();
    let (code, out, err) = d.deploy(&[]);
    assert_eq!(code, 0, "{out}{err}");
    let mut socket = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    socket
        .write_all(b"GET /spawn/helper HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    socket.read_to_string(&mut response).unwrap();
    assert!(response.contains("exit=0\n"), "{response}");
    for name in ["libc=", "loader="] {
        let line = response
            .lines()
            .find(|l| l.starts_with(name))
            .unwrap_or_else(|| panic!("{response}"));
        assert!(
            line.contains("/containers/") && line.contains("/root/"),
            "{line}"
        );
    }
}

/// A native spec where `api`, the `seed` job and a scaled worker share the repository `registry.example/app`, and
/// `db` uses another. `root` is the directory every host path lies under.
fn points_spec(root: &str) -> String {
    let digest = format!("sha256:{}", "0".repeat(64));
    let limits = "    limits: {cpu_millis: 500, disk_mb: 256}\n";
    format!(
        "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: {root}/fastenv.sock, token_file: {root}/fastenv.token, deployment: shop}}\nqueue_api: {{address: '127.0.0.1:7443', server_name: api.internal, tenant: shop, ca_file: {root}/ca.pem, cert_file: {root}/ctl.pem, key_file: {root}/ctl.key, worker_ca_file: {root}/ca.pem, worker_ca_key_file: {root}/ca.key}}\nruntime:\n  root: {root}/melt\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: seed\n    image: registry.example/app:2@{digest}\n    entrypoint: [/app/hello, seed]\n    profile: native-service\n    volumes: {{seeded: /var/lib/seeded}}\n    database: {{role: postgres, name: app, endpoint: {root}/pg/seed, socket: 6543, volume: pg-seed}}\n{limits}services:\n  - name: api\n    image: registry.example/app:1@{digest}\n    entrypoint: [/app/hello]\n    profile: native-service\n    secrets: {{token: {root}/secrets/token}}\n    volumes: {{data: /var/lib/data}}\n    database: {{role: app_rw, name: app, endpoint: {root}/pg/api, socket: 6543, volume: pg-app, path: /var/run/app-db}}\n    health: {{kind: http, port: 9100, path: /healthz}}\n{limits}  - name: worker\n    image: registry.example/app@{digest}\n    entrypoint: [/app/hello, work]\n    profile: native-worker\n    secrets: {{model-key: {root}/secrets/model-key}}\n    scale: {{max: 2}}\n    lease_volume: {{volume: lease, volume_dir: {root}/lease, path: /run/melt-lease}}\n{limits}  - name: db\n    image: registry.example/db:1@{digest}\n    entrypoint: [/db]\n    profile: native-service\n    secrets: {{db-password: {root}/secrets/db-password}}\n    volumes: {{pgdata: /var/lib/postgresql/data}}\n    health: {{kind: tcp, port: 6543}}\n{limits}"
    )
}

/// The layer's entry names, as `tar -tzf` lists them, with no trailing slash.
fn listed(layout: &Path) -> std::collections::BTreeSet<String> {
    let out = Command::new("tar")
        .arg("-tzf")
        .arg(layer_blob(layout))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| l.trim_end_matches('/').to_string())
        .collect()
}

/// Build the hello binary into `<dir>/<out>`, with the points of `spec` for `registry.example/app` when given.
fn build_points(d: &Dirs, out: &str, spec: Option<&str>) -> (PathBuf, String) {
    let out = d.dir.join(out);
    let mut args = vec!["--binary", path(hello_binary()), "--out", path(&out)];
    let file = out.with_extension("yaml");
    if let Some(text) = spec {
        fs::write(&file, text).unwrap();
        args.extend([
            "--points-from",
            path(&file),
            "--repository",
            "registry.example/app",
        ]);
    }
    let (code, so, se) = build(&args);
    assert_eq!(code, 0, "{so}{se}");
    let digest = digest_of(&so);
    (out, digest)
}

#[test]
fn points_from_a_spec_cover_every_workload_of_the_repository() {
    let d = Dirs::new("points");
    // No host path of the spec exists, and no secret file is read.
    let spec = points_spec("/nonexistent/points-run");
    let (plain, plain_digest) = build_points(&d, "plain", None);
    let (a, a_digest) = build_points(&d, "a", Some(&spec));
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let (_, b_digest) = build_points(&d, "b", Some(&spec));
    assert_eq!(a_digest, b_digest);
    assert_ne!(a_digest, plain_digest);
    let before = listed(&plain);
    let after = listed(&a);
    assert!(before.is_subset(&after), "{before:?} {after:?}");
    let added: Vec<&str> = after.difference(&before).map(String::as_str).collect();
    // The union of the secret files, volume paths, broker in-job paths and lease volume path of `seed`, `api` and
    // `worker`, with their missing parents. Nothing of `db`, and not the scaled worker's secret, which is leased.
    assert_eq!(
        added,
        vec![
            "run",
            "run/melt-db",
            "run/melt-db/pg-seed",
            "run/melt-lease",
            "run/secrets",
            "run/secrets/token",
            "var",
            "var/lib",
            "var/lib/data",
            "var/lib/seeded",
            "var/run",
            "var/run/app-db",
        ]
    );
    // A repository no workload names, and one flag without the other, are refused by name.
    let file = d.dir.join("a.yaml");
    let out = d.dir.join("none");
    for (extra, want) in [
        (
            vec![
                "--points-from",
                path(&file),
                "--repository",
                "registry.example/gone",
            ],
            "no job or service of the spec names an image of that repository",
        ),
        (
            vec!["--points-from", path(&file)],
            "--points-from and --repository go together",
        ),
    ] {
        let mut args = vec!["--binary", path(hello_binary()), "--out", path(&out)];
        args.extend(extra);
        let (code, _, err) = build(&args);
        assert_eq!(code, 2, "{err}");
        assert!(err.contains(want), "{err}");
    }
    assert!(!out.exists());
}

#[test]
fn points_do_not_depend_on_host_directories() {
    let d = Dirs::new("hostdirs");
    // Every broker endpoint, volume_dir and secret host path differs, as under two runtime roots.
    let (a, a_digest) = build_points(&d, "a", Some(&points_spec("/nonexistent/runtime-one")));
    let (_, b_digest) = build_points(&d, "b", Some(&points_spec("/nonexistent/runtime-two")));
    assert_eq!(a_digest, b_digest);
    let names = listed(&a);
    assert!(names.contains("run/secrets/token"), "{names:?}");
    assert!(
        !names.iter().any(|n| n.contains("nonexistent")),
        "a host path in the layer: {names:?}"
    );
}

/// `melt image verify <layout>` with `TARGET_DIGEST` set to `target`, or unset.
fn verify(layout: &Path, target: Option<&str>) -> (i32, String, String) {
    let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak());
    cmd.args(["image", "verify"])
        .arg(layout)
        .env_remove("TARGET_DIGEST");
    if let Some(target) = target {
        cmd.env("TARGET_DIGEST", target);
    }
    let out = cmd.output().unwrap();
    (
        out.status.code().unwrap(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// A built layout and the digest `melt image build` printed for it.
fn built_layout(d: &Dirs) -> (PathBuf, String) {
    let out = d.dir.join("layout");
    let (code, so, se) = build(&["--binary", path(hello_binary()), "--out", path(&out)]);
    assert_eq!(code, 0, "{so}{se}");
    (out, digest_of(&so))
}

#[test]
fn verify_exits_0_on_the_digest_the_build_printed() {
    let d = Dirs::new("verify-match");
    let (layout, digest) = built_layout(&d);
    let (code, so, se) = verify(&layout, Some(&digest));
    assert_eq!(code, 0, "{so}{se}");
    assert_eq!(
        so,
        format!("image verify: {} is {digest}\n", layout.display())
    );
}

#[test]
fn verify_exits_1_naming_both_digests_on_a_mismatch() {
    let d = Dirs::new("verify-differs");
    let (layout, digest) = built_layout(&d);
    let other = format!("sha256:{}", "a".repeat(64));
    let (code, so, se) = verify(&layout, Some(&other));
    assert_eq!(code, 1, "{so}{se}");
    assert_eq!(
        se,
        format!("image verify: layout digest {digest} is not TARGET_DIGEST {other}\n")
    );
    assert!(so.is_empty(), "{so}");
}

#[test]
fn verify_exits_2_when_the_target_digest_is_unset_or_no_digest() {
    let d = Dirs::new("verify-unset");
    let (layout, digest) = built_layout(&d);
    let upper = format!("sha256:{}", "A".repeat(64));
    let bare = digest.trim_start_matches("sha256:").to_owned();
    for target in [
        None,
        Some(""),
        Some("sha256:abc"),
        Some(upper.as_str()),
        Some(bare.as_str()),
    ] {
        let (code, so, se) = verify(&layout, target);
        assert_eq!(code, 2, "{target:?}: {so}{se}");
        assert!(se.contains("TARGET_DIGEST"), "{target:?}: {se}");
        assert!(so.is_empty(), "{so}");
    }
}

#[test]
fn verify_exits_1_when_the_layout_does_not_hold_what_its_index_names() {
    let d = Dirs::new("verify-tampered");
    let (layout, digest) = built_layout(&d);
    let manifest = layout
        .join("blobs/sha256")
        .join(digest.trim_start_matches("sha256:"));
    let mut bytes = fs::read(&manifest).unwrap();
    bytes.push(b'\n');
    fs::write(&manifest, bytes).unwrap();
    let (code, so, se) = verify(&layout, Some(&digest));
    assert_eq!(code, 1, "{so}{se}");
    assert!(se.contains("does not match its digest"), "{se}");
    let (code, so, se) = verify(&d.dir.join("no-layout"), Some(&digest));
    assert_eq!(code, 1, "{so}{se}");
    assert!(se.contains("index.json"), "{se}");
}

// ---- `melt image extend` (feature melt-image-adds-mount-points-to-an-upstream-image) ------------------------

/// The two mount points of a native snapshot tool job.
const SNAPSHOT_POINTS: [&str; 4] = [
    "--mount-dir",
    "/run/snapshot",
    "--mount-dir",
    "/run/pg-brokers",
];

/// Run `melt image extend`, with `SSL_CERT_FILE` naming `ca` when given.
fn extend_trusting(args: &[&str], ca: Option<&Path>) -> (i32, String, String) {
    let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak());
    cmd.args(["image", "extend"]).args(args);
    if let Some(ca) = ca {
        cmd.env("SSL_CERT_FILE", ca);
    }
    let out = cmd.output().unwrap();
    (
        out.status.code().unwrap(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// `melt image extend --base-layout <layout> --base-digest <digest> --out <out>` with `points`.
fn extend_layout(
    layout: &Path,
    digest: &str,
    out: &Path,
    points: &[&str],
) -> (i32, String, String) {
    let mut args = vec![
        "--base-layout",
        path(layout),
        "--base-digest",
        digest,
        "--out",
        path(out),
    ];
    args.extend_from_slice(points);
    extend_trusting(&args, None)
}

/// One entry of a fixture layer: path, type, mode, uid (the gid is one below it), and the contents or link target.
type Entry = (&'static str, tar::EntryType, u32, u64, &'static str);

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(bytes).unwrap();
    e.finish().unwrap()
}

/// A gzip layer of `entries`, and the diff ID of its tar.
fn gz_layer(entries: &[Entry]) -> (Vec<u8>, String) {
    let plain = tar_of(entries);
    (gzip(&plain), sha(&plain))
}

fn tar_of(entries: &[Entry]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for (name, kind, mode, uid, body) in entries {
        let mut h = tar::Header::new_ustar();
        h.set_entry_type(*kind);
        h.set_mode(*mode);
        h.set_uid(*uid);
        h.set_gid(uid.saturating_sub(1));
        h.set_mtime(1_700_000_000);
        if *kind == tar::EntryType::Symlink {
            h.set_size(0);
            b.append_link(&mut h, name, body).unwrap();
        } else {
            h.set_size(body.len() as u64);
            b.append_data(&mut h, name, body.as_bytes()).unwrap();
        }
    }
    b.into_inner().unwrap()
}

/// The two layers of the upstream-shaped base: neither holds `/run/snapshot` or `/run/pg-brokers`.
fn base_layers() -> [(Vec<u8>, String); 2] {
    use tar::EntryType::{Directory as D, Regular as F, Symlink as L};
    let passwd =
        "root:x:0:0:root:/root:/bin/sh\npostgres:x:999:999::/var/lib/postgresql:/bin/bash\n";
    [
        gz_layer(&[
            ("etc", D, 0o755, 0, ""),
            ("etc/passwd", F, 0o644, 0, passwd),
            ("run", D, 0o751, 0, ""),
            ("var", D, 0o755, 0, ""),
            ("var/lib", D, 0o755, 0, ""),
            ("var/lib/postgresql", D, 0o1700, 999, ""),
            ("var/run", L, 0o777, 0, "/run"),
        ]),
        gz_layer(&[
            ("usr", D, 0o755, 0, ""),
            ("usr/hello", F, 0o755, 0, "the top layer"),
        ]),
    ]
}

fn put(layout: &Path, bytes: &[u8]) -> serde_json::Value {
    let digest = sha(bytes);
    fs::create_dir_all(layout.join("blobs/sha256")).unwrap();
    fs::write(blob_path(layout, &digest), bytes).unwrap();
    serde_json::json!({"digest": digest, "size": bytes.len()})
}

fn blob_path(layout: &Path, digest: &str) -> PathBuf {
    layout
        .join("blobs/sha256")
        .join(digest.strip_prefix("sha256:").unwrap())
}

fn json_blob(layout: &Path, digest: &str) -> serde_json::Value {
    serde_json::from_slice(&fs::read(blob_path(layout, digest)).unwrap()).unwrap()
}

/// The two-layer base as an OCI layout at `dir`. Returns its manifest digest.
fn base_layout(dir: &Path) -> String {
    let layers = base_layers();
    let config = serde_json::json!({
        "architecture": if cfg!(target_arch = "aarch64") { "arm64" } else { "amd64" },
        "os": "linux",
        "config": {
            "User": "postgres",
            "Entrypoint": ["docker-entrypoint.sh"],
            "Env": ["PGDATA=/var/lib/postgresql/data", "LANG=en_US.utf8"],
        },
        "history": [{"created_by": "one"}, {"created_by": "two"}],
        "rootfs": {"type": "layers", "diff_ids": [layers[0].1, layers[1].1]},
    });
    let mut config = put(dir, &serde_json::to_vec(&config).unwrap());
    config["mediaType"] = "application/vnd.oci.image.config.v1+json".into();
    let described: Vec<serde_json::Value> = layers
        .iter()
        .map(|(gz, _)| {
            let mut d = put(dir, gz);
            d["mediaType"] = "application/vnd.oci.image.layer.v1.tar+gzip".into();
            d
        })
        .collect();
    let manifest = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": config,
        "layers": described,
    });
    let m = put(dir, &serde_json::to_vec(&manifest).unwrap());
    fs::write(dir.join("oci-layout"), r#"{"imageLayoutVersion":"1.0.0"}"#).unwrap();
    m["digest"].as_str().unwrap().to_string()
}

/// `melt image build` of the hello-service over a pinned runtime layout, with one mount point and one variable.
fn compose(base: &Path, pin: &str, out: &Path, extra: &[&str]) -> (i32, String, String) {
    let mut args = vec![
        "--binary",
        path(hello_binary()),
        "--base-layout",
        path(base),
        "--base-digest",
        pin,
        "--out",
        path(out),
        "--user",
        "123:456",
        "--mount-dir",
        "/run/data",
        "--env",
        "LANG=C",
    ];
    args.extend_from_slice(extra);
    build(&args)
}

/// Write into `layout` a variant of its image `digest`: `change` edits the config, and `layer`, where given, goes on
/// top. Every blob is correctly hashed. Returns the variant's manifest digest.
fn variant(
    layout: &Path,
    digest: &str,
    layer: Option<&[Entry]>,
    change: impl FnOnce(&mut serde_json::Value),
) -> String {
    let mut manifest = json_blob(layout, digest);
    let mut config = json_blob(layout, manifest["config"]["digest"].as_str().unwrap());
    if let Some(entries) = layer {
        let (gz, diff_id) = gz_layer(entries);
        let mut desc = put(layout, &gz);
        desc["mediaType"] = "application/vnd.oci.image.layer.v1.tar+gzip".into();
        manifest["layers"].as_array_mut().unwrap().push(desc);
        let ids = config["rootfs"]["diff_ids"].as_array_mut().unwrap();
        ids.push(diff_id.into());
    }
    change(&mut config);
    let mut desc = put(layout, &serde_json::to_vec(&config).unwrap());
    desc["mediaType"] = manifest["config"]["mediaType"].clone();
    manifest["config"] = desc;
    let m = put(layout, &serde_json::to_vec(&manifest).unwrap());
    m["digest"].as_str().unwrap().to_string()
}

#[test]
fn a_composed_image_is_reproducible_and_keeps_the_pinned_runtime() {
    let d = Dirs::new("compose");
    let base = d.dir.join("base");
    let plain = base_layout(&base);
    // Default arguments belong to the runtime's own entrypoint.
    let pin = variant(&base, &plain, None, |c| {
        c["config"]["Cmd"] = serde_json::json!(["postgres"])
    });
    let assets = d.assets();
    let extra = ["--assets", path(&assets), "--mount-file", "/run/key"];
    let first = d.dir.join("first");
    let (code, so, se) = compose(&base, &pin, &first, &extra);
    assert_eq!(code, 0, "{so}{se}");
    let digest = digest_of(&so);
    // Let the clock move: nothing time-dependent may reach the output.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let (code, so, se) = compose(&base, &pin, &d.dir.join("second"), &extra);
    assert_eq!(code, 0, "{so}{se}");
    assert_eq!(digest, digest_of(&so));

    // The base layers stay, byte for byte, below one new layer.
    let (manifest, held) = (json_blob(&first, &digest), json_blob(&base, &pin));
    let (layers, below) = (
        manifest["layers"].as_array().unwrap(),
        held["layers"].as_array().unwrap(),
    );
    assert_eq!(layers.len(), below.len() + 1);
    assert_eq!(&layers[..below.len()], &below[..]);
    for layer in below {
        let blob = layer["digest"].as_str().unwrap();
        assert_eq!(
            fs::read(blob_path(&first, blob)).unwrap(),
            fs::read(blob_path(&base, blob)).unwrap()
        );
    }
    // The new layer adds the application and the points, and replaces no base file, mode or owner.
    assert_eq!(
        added(&first, &digest),
        [
            "app",
            "app/hello",
            "app/web",
            "app/web/css",
            "app/web/css/app.css",
            "app/web/index.html",
            "run",
            "run/data",
            "run/key"
        ]
    );
    let after = merged(&first, &digest);
    for (name, entry) in merged(&base, &pin) {
        assert_eq!(after[&name], entry, "{name}");
    }
    assert_eq!(after["run/data"].0, tar::EntryType::Directory);
    assert_eq!(after["run/key"].0, tar::EntryType::Regular);

    let config = json_blob(&first, manifest["config"]["digest"].as_str().unwrap());
    assert_eq!(
        config["config"],
        serde_json::json!({
            "Entrypoint": ["/app/hello"],
            "Env": ["PGDATA=/var/lib/postgresql/data", "LANG=C"],
            "User": "123:456",
            "WorkingDir": "/app",
        })
    );
    assert_eq!(config["rootfs"]["diff_ids"].as_array().unwrap().len(), 3);
    assert_no_staging(&d.dir);
}

#[test]
fn a_composition_refuses_a_bad_base_or_a_conflicting_path_and_publishes_nothing() {
    use tar::EntryType::{Directory as D, Regular as F};
    let d = Dirs::new("compose-refuse");
    let base = d.dir.join("base");
    let good = base_layout(&base);
    let refuse = |name: &str, base: &Path, pin: &str, extra: &[&str], why: &str| {
        let out = d.dir.join(name);
        let (code, so, se) = compose(base, pin, &out, extra);
        assert_ne!(code, 0, "{name}: {so}");
        assert!(se.contains(why), "{name}: {se}");
        assert!(!out.exists(), "{name} left an output");
        assert_no_staging(&d.dir);
    };

    // A path the runtime already holds, or reaches through a link.
    let conflict = "conflicts with the base image";
    for (name, extra) in [
        ("point-on-file", ["--mount-file", "/usr/hello"]),
        ("point-dir-on-file", ["--mount-dir", "/usr/hello"]),
        ("point-below-link", ["--mount-dir", "/var/run/data"]),
    ] {
        refuse(name, &base, &good, &extra, conflict);
    }
    let taken = variant(
        &base,
        &good,
        Some(&[("app/hello", F, 0o755, 0, "x")]),
        |_| {},
    );
    refuse("app-on-file", &base, &taken, &[], conflict);
    // A point that would hide the application, and a malformed variable.
    let hide = "hide an application file";
    refuse("hide-app", &base, &good, &["--mount-dir", "/app"], hide);
    let binary = ["--mount-file", "/app/hello"];
    refuse("hide-binary", &base, &good, &binary, hide);
    refuse("bad-env", &base, &good, &["--env", "PATH"], "KEY=VALUE");
    // A root-only /app would make the declared non-root entrypoint inaccessible.
    let locked = variant(&base, &good, Some(&[("app", D, 0o700, 0, "")]), |_| {});
    refuse("locked-app", &base, &locked, &[], "not searchable");

    let other = variant(&base, &good, None, |c| c["architecture"] = "s390x".into());
    refuse("platform", &base, &other, &[], "is for linux/s390x");
    // Correctly hashed blobs can still claim the wrong uncompressed digest.
    let none = variant(&base, &good, None, |c| {
        c["rootfs"]["diff_ids"] = serde_json::json!([])
    });
    refuse("diff-count", &base, &none, &[], "diff_ids count");
    let wrong = variant(&base, &good, None, |c| {
        c["rootfs"]["diff_ids"][0] = format!("sha256:{}", "0".repeat(64)).into()
    });
    refuse(
        "diff-hash",
        &base,
        &wrong,
        &[],
        "does not match its diff_id",
    );

    // A pin the layout does not hold, then each blob the pin reaches, changed in place.
    let absent = format!("sha256:{}", "a".repeat(64));
    refuse("absent", &base, &absent, &[], &"a".repeat(64));
    let manifest = json_blob(&base, &good);
    for (name, digest) in [
        ("manifest", good.as_str()),
        ("config", manifest["config"]["digest"].as_str().unwrap()),
        ("layer", manifest["layers"][0]["digest"].as_str().unwrap()),
    ] {
        let copy = d.dir.join(format!("base-{name}"));
        assert_eq!(base_layout(&copy), good);
        // The same length, so only the digest can tell.
        flip_byte(&blob_path(&copy, digest));
        refuse(name, &copy, &good, &[], "its content hashes to");
    }
}

/// The uncompressed tar of one gzip layer blob of a layout.
fn layer_plain(layout: &Path, descriptor: &serde_json::Value) -> Vec<u8> {
    let gz = fs::read(blob_path(layout, descriptor["digest"].as_str().unwrap())).unwrap();
    let mut plain = Vec::new();
    flate2::read::GzDecoder::new(&gz[..])
        .read_to_end(&mut plain)
        .unwrap();
    plain
}

/// The uid and gid of an entry.
type Owner = (u64, u64);

/// Path, type, mode, owner and time of each entry of one layer, in order.
fn entries_of(plain: &[u8]) -> Vec<(String, tar::EntryType, u32, Owner, u64)> {
    tar::Archive::new(plain)
        .entries()
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            let name = e.path().unwrap().to_str().unwrap().to_string();
            let h = e.header();
            (
                name.trim_end_matches('/').to_string(),
                h.entry_type(),
                h.mode().unwrap(),
                (h.uid().unwrap(), h.gid().unwrap()),
                h.mtime().unwrap(),
            )
        })
        .collect()
}

/// Every entry of the image's layers, a later layer's over an earlier one's: type, mode and owner by path.
fn merged(layout: &Path, digest: &str) -> BTreeMap<String, (tar::EntryType, u32, Owner)> {
    json_blob(layout, digest)["layers"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|l| entries_of(&layer_plain(layout, l)))
        .map(|(name, kind, mode, owner, _)| (name, (kind, mode, owner)))
        .collect()
}

/// The entries of the layer an extend added, in order. None carries a time.
fn added(layout: &Path, digest: &str) -> Vec<String> {
    let manifest = json_blob(layout, digest);
    let top = manifest["layers"].as_array().unwrap().last().unwrap();
    entries_of(&layer_plain(layout, top))
        .into_iter()
        .map(|(name, _, _, _, time)| {
            assert_eq!(time, 0, "{name}");
            name
        })
        .collect()
}

/// No working directory of an extend is left in `dir`.
fn assert_no_staging(dir: &Path) {
    for e in fs::read_dir(dir).unwrap() {
        let name = e.unwrap().file_name().into_string().unwrap();
        assert!(!name.contains("melt-extend"), "{name}");
    }
}

#[test]
fn an_extended_image_holds_the_points_and_keeps_the_base() {
    let d = Dirs::new("extend");
    let base = d.dir.join("base");
    let base_digest = base_layout(&base);
    let before = merged(&base, &base_digest);
    for p in ["run/snapshot", "run/pg-brokers"] {
        assert!(!before.contains_key(p), "{p}");
    }
    let out = d.dir.join("extended");
    let (code, so, se) = extend_layout(&base, &base_digest, &out, &SNAPSHOT_POINTS);
    assert_eq!(code, 0, "{so}{se}");
    assert!(so.contains(&format!("layout: {}\n", out.display())), "{so}");
    let digest = digest_of(&so);
    assert_ne!(digest, base_digest);

    // The printed digest is the layout's image.
    assert_eq!(sha(&fs::read(blob_path(&out, &digest)).unwrap()), digest);
    assert_eq!(verify(&out, Some(&digest)).0, 0);

    // Both points are plain directories, and the parent the base had keeps its mode.
    let after = merged(&out, &digest);
    for p in ["run/snapshot", "run/pg-brokers"] {
        assert_eq!(
            after.get(p),
            Some(&(tar::EntryType::Directory, 0o755, (0, 0))),
            "{p}: {after:?}"
        );
    }
    assert_eq!(after["run"], (tar::EntryType::Directory, 0o751, (0, 0)));
    assert_eq!(
        added(&out, &digest),
        ["run", "run/pg-brokers", "run/snapshot"]
    );

    // Both base layers, byte for byte, under their own descriptors.
    let (old, new) = (json_blob(&base, &base_digest), json_blob(&out, &digest));
    let layers = new["layers"].as_array().unwrap();
    assert_eq!(layers.len(), 3);
    assert_eq!(&layers[..2], old["layers"].as_array().unwrap().as_slice());
    for (l, (gz, _)) in layers.iter().zip(base_layers()) {
        let kept = fs::read(blob_path(&out, l["digest"].as_str().unwrap())).unwrap();
        assert_eq!(kept, gz);
    }

    // The base config, with the new layer's diff ID added.
    let config = |layout: &Path, m: &serde_json::Value| {
        json_blob(layout, m["config"]["digest"].as_str().unwrap())
    };
    let (was, is) = (config(&base, &old), config(&out, &new));
    assert_eq!(is["config"], was["config"]);
    assert_eq!(is["config"]["User"], "postgres");
    assert_eq!(is["config"]["Entrypoint"][0], "docker-entrypoint.sh");
    assert_eq!(is["config"]["Env"][0], "PGDATA=/var/lib/postgresql/data");
    assert_eq!(
        (&is["os"], &is["architecture"]),
        (&was["os"], &was["architecture"])
    );
    let ids = is["rootfs"]["diff_ids"].as_array().unwrap();
    assert_eq!(ids.len(), 3);
    assert_eq!(
        &ids[..2],
        was["rootfs"]["diff_ids"].as_array().unwrap().as_slice()
    );
    assert_eq!(ids[2], sha(&layer_plain(&out, &layers[2])).as_str());
    assert_eq!(is["history"].as_array().unwrap().len(), 3);

    // The base is as it was.
    assert_eq!(json_blob(&base, &base_digest), old);
    assert_eq!(merged(&base, &base_digest), before);
    assert_no_staging(&d.dir);
}

#[test]
fn an_extend_writes_over_no_entry_the_base_holds() {
    let d = Dirs::new("extend-held");
    let base = d.dir.join("base");
    let base_digest = base_layout(&base);
    // An existing file point and directory point, and a point under a directory another user owns. An empty `--out`
    // directory is accepted.
    let out = d.dir.join("extended");
    fs::create_dir_all(&out).unwrap();
    let (code, so, se) = extend_layout(
        &base,
        &base_digest,
        &out,
        &[
            "--mount-file",
            "/etc/passwd",
            "--mount-dir",
            "/var/lib",
            "--mount-dir",
            "/var/lib/postgresql/wal/archive",
        ],
    );
    assert_eq!(code, 0, "{so}{se}");
    let digest = digest_of(&so);
    assert_eq!(
        added(&out, &digest),
        [
            "var",
            "var/lib",
            "var/lib/postgresql",
            "var/lib/postgresql/wal",
            "var/lib/postgresql/wal/archive",
        ]
    );
    assert_eq!(
        merged(&out, &digest)["var/lib/postgresql"],
        (tar::EntryType::Directory, 0o1700, (999, 998))
    );
}

/// An upstream-shaped base melt's own builds never make: Docker media types, a layer of two gzip members, whiteouts,
/// an inline copy of the config and no history.
#[test]
fn an_extend_reads_an_upstream_base_as_fastenv_expands_it() {
    use tar::EntryType::{Directory as D, Regular as F, Symlink as L};
    let d = Dirs::new("extend-docker");
    let base = d.dir.join("base");
    // The link is in the second gzip member only.
    let first = tar_of(&[
        ("data", D, 0o750, 999, ""),
        ("opt", D, 0o700, 7, ""),
        ("srv", D, 0o755, 0, ""),
    ]);
    // Cut before the tar's two end blocks, so the members join into one tar.
    let (head, tail) = (
        &first[..first.len() - 1024],
        tar_of(&[("srv/link", L, 0o777, 0, "/data")]),
    );
    let mut two_members = gzip(head);
    two_members.extend(gzip(&tail));
    let lower = (two_members, sha(&[head, tail.as_slice()].concat()));
    // `opt` is removed and made again without an entry of its own. A whiteout after an entry of its own layer
    // removes nothing of that layer.
    let upper = gz_layer(&[
        (".wh.opt", F, 0o644, 0, ""),
        ("opt/new", F, 0o644, 0, "new"),
        ("kept", L, 0o777, 0, "/data"),
        (".wh.kept", F, 0o644, 0, ""),
    ]);
    let config = serde_json::json!({
        "architecture": if cfg!(target_arch = "aarch64") { "arm64" } else { "amd64" },
        "os": "linux",
        "rootfs": {"type": "layers", "diff_ids": [lower.1, upper.1]},
    });
    let mut config = put(&base, &serde_json::to_vec(&config).unwrap());
    config["mediaType"] = "application/vnd.docker.container.image.v1+json".into();
    config["data"] = "e30=".into();
    let layers: Vec<serde_json::Value> = [&lower.0, &upper.0]
        .into_iter()
        .map(|gz| {
            let mut l = put(&base, gz);
            l["mediaType"] = "application/vnd.docker.image.rootfs.diff.tar.gzip".into();
            l
        })
        .collect();
    let docker = "application/vnd.docker.distribution.manifest.v2+json";
    let manifest = serde_json::json!({
        "schemaVersion": 2, "mediaType": docker, "config": config, "layers": layers,
    });
    let m = put(&base, &serde_json::to_vec(&manifest).unwrap());
    let base_digest = m["digest"].as_str().unwrap().to_string();
    fs::write(base.join("oci-layout"), r#"{"imageLayoutVersion":"1.0.0"}"#).unwrap();

    for (point, link) in [("/srv/link/x", "/srv/link"), ("/kept/x", "/kept")] {
        let out = d.dir.join("refused");
        let (code, so, se) = extend_layout(&base, &base_digest, &out, &["--mount-dir", point]);
        assert_eq!(code, 2, "{point}: {so}{se}");
        assert!(se.contains(&format!("{link} is a symbolic link")), "{se}");
        assert!(!out.exists());
    }

    let out = d.dir.join("extended");
    let (code, so, se) = extend_layout(
        &base,
        &base_digest,
        &out,
        &["--mount-dir", "/data/sub", "--mount-dir", "/opt/mnt"],
    );
    assert_eq!(code, 0, "{so}{se}");
    let digest = digest_of(&so);
    let new = json_blob(&out, &digest);
    assert_eq!(new["mediaType"], docker);
    let top = &new["layers"][2];
    assert_eq!(
        top["mediaType"],
        "application/vnd.docker.image.rootfs.diff.tar.gzip"
    );
    assert!(new["config"].get("data").is_none(), "{new}");
    let config = json_blob(&out, new["config"]["digest"].as_str().unwrap());
    assert!(config.get("history").is_none(), "{config}");
    let written: BTreeMap<String, (u32, Owner)> = entries_of(&layer_plain(&out, top))
        .into_iter()
        .map(|(name, _, mode, owner, _)| (name, (mode, owner)))
        .collect();
    assert_eq!(written["data"], (0o750, (999, 998)));
    // The removed directory's mode and owner do not come back.
    assert_eq!(written["opt"], (0o755, (0, 0)));
}

#[test]
fn two_extends_of_one_base_with_the_same_points_print_the_same_digest() {
    let d = Dirs::new("extend-repro");
    let base = d.dir.join("base");
    let base_digest = base_layout(&base);
    let run = |out: &str, points: &[&str]| {
        let (code, so, se) = extend_layout(&base, &base_digest, &d.dir.join(out), points);
        assert_eq!(code, 0, "{so}{se}");
        digest_of(&so)
    };
    let a = run("a", &SNAPSHOT_POINTS);
    // Let the clock move: nothing time-dependent may reach the output.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_eq!(a, run("b", &SNAPSHOT_POINTS));
    assert_eq!(
        fs::read(d.dir.join("a/index.json")).unwrap(),
        fs::read(d.dir.join("b/index.json")).unwrap()
    );
    assert_ne!(a, run("c", &SNAPSHOT_POINTS[..2]));
}

#[test]
fn a_base_from_a_registry_gives_the_digest_the_disk_form_gives_for_the_hosts_child() {
    let d = Dirs::new("extend-registry");
    let [one, two] = base_layers();
    let image = support_registry::two_platform_image(&[one.0, two.0]);
    let ca = d.dir.join("ca.pem");
    let upstream = support_registry::Upstream::start(&image, &ca);
    // The same image on disk: the index, and every blob this host's child names.
    let disk = d.dir.join("disk");
    for digest in &image.host {
        put(&disk, &image.blobs[digest]);
    }
    fs::write(disk.join("oci-layout"), r#"{"imageLayoutVersion":"1.0.0"}"#).unwrap();
    let (code, so, se) = extend_layout(
        &disk,
        &image.index,
        &d.dir.join("from-disk"),
        &SNAPSHOT_POINTS,
    );
    assert_eq!(code, 0, "{so}{se}");
    let from_disk = digest_of(&so);

    let name = format!(
        "127.0.0.1:{}/library/postgres:16@{}",
        upstream.port, image.index
    );
    let from_registry = |out: &Path| {
        let mut args = vec!["--base", name.as_str(), "--out", path(out)];
        args.extend(SNAPSHOT_POINTS);
        extend_trusting(&args, Some(&ca))
    };
    let out = d.dir.join("from-registry");
    let (code, so, se) = from_registry(&out);
    assert_eq!(code, 0, "{so}{se}");
    assert_eq!(digest_of(&so), from_disk);
    // The host's child was extended, and nothing of the other platform was asked for.
    let manifest = json_blob(&out, &from_disk);
    assert_eq!(manifest["layers"].as_array().unwrap().len(), 3);
    let asked = upstream.log.lock().unwrap().clone();
    assert!(!asked.is_empty());
    for other in &image.other {
        assert!(
            !asked.iter().any(|l| l.contains(other.as_str())),
            "{asked:?}"
        );
    }

    // A blob the registry serves that does not match its digest is refused by name, and nothing is written.
    let layer = manifest["layers"][1]["digest"]
        .as_str()
        .unwrap()
        .to_string();
    upstream.blobs.lock().unwrap().get_mut(&layer).unwrap()[0] ^= 1;
    let out = d.dir.join("tampered");
    let (code, so, se) = from_registry(&out);
    assert_eq!(code, 2, "{so}{se}");
    assert!(se.contains(&layer), "{se}");
    assert!(!out.exists());
    assert_no_staging(&d.dir);
}

#[test]
fn an_extend_refuses_by_name_and_writes_nothing() {
    let d = Dirs::new("extend-refuse");
    let base = d.dir.join("base");
    let base_digest = base_layout(&base);
    let refused = |layout: &Path, points: &[&str], wants: &[&str]| {
        let out = d.dir.join("out");
        let (code, so, se) = extend_layout(layout, &base_digest, &out, points);
        assert_eq!(code, 2, "{points:?}: {so}{se}");
        assert!(so.is_empty(), "{so}");
        for want in wants {
            assert!(se.contains(want), "{points:?}: {want:?} not in {se}");
        }
        assert!(!out.exists(), "{points:?} wrote --out");
    };
    refused(&base, &[], &["no point is named"]);
    // A parent that is a symbolic link, and one that is a file.
    refused(
        &base,
        &["--mount-dir", "/var/run/snapshot"],
        &["\"/var/run/snapshot\"", "/var/run is a symbolic link"],
    );
    refused(
        &base,
        &["--mount-dir", "/etc/passwd/x"],
        &["\"/etc/passwd/x\"", "/etc/passwd is a file"],
    );
    // The point itself a link, or of the other kind.
    refused(
        &base,
        &["--mount-dir", "/var/run"],
        &["/var/run is a symbolic link"],
    );
    refused(
        &base,
        &["--mount-dir", "/usr/hello"],
        &["/usr/hello is a file"],
    );
    refused(&base, &["--mount-file", "/usr"], &["/usr is a directory"]);
    // The rules of a build, and a name that would be a whiteout over the base.
    refused(
        &base,
        &["--mount-dir", "/tmp/x"],
        &["\"/tmp/x\"", "/proc, /dev or /tmp"],
    );
    refused(&base, &["--mount-file", "/etc/.wh.passwd"], &["whiteout"]);

    // A tampered base blob: a layer, the config, and the manifest.
    let manifest = json_blob(&base, &base_digest);
    let blobs = [
        manifest["layers"][1]["digest"].as_str().unwrap(),
        manifest["config"]["digest"].as_str().unwrap(),
        base_digest.as_str(),
    ];
    for (i, blob) in blobs.iter().enumerate() {
        let tampered = d.dir.join(format!("tampered-{i}"));
        base_layout(&tampered);
        let file = blob_path(&tampered, blob);
        let mut bytes = fs::read(&file).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        fs::write(&file, bytes).unwrap();
        refused(&tampered, &SNAPSHOT_POINTS, &[blob]);
    }

    // `--out` that holds anything, a directory or a file, is refused and left as it is.
    let full = d.dir.join("full");
    fs::create_dir_all(&full).unwrap();
    fs::write(full.join("keep"), "kept").unwrap();
    let file = d.dir.join("file");
    fs::write(&file, "kept").unwrap();
    for out in [&full, &file] {
        let (code, so, se) = extend_layout(&base, &base_digest, out, &SNAPSHOT_POINTS);
        assert_eq!(code, 2, "{so}{se}");
        assert!(
            se.contains("is not empty") && se.contains(path(out)),
            "{se}"
        );
    }
    assert_eq!(fs::read_dir(&full).unwrap().count(), 1);
    assert_eq!(fs::read_to_string(full.join("keep")).unwrap(), "kept");
    assert_eq!(fs::read_to_string(&file).unwrap(), "kept");
    assert_no_staging(&d.dir);
}

#[test]
fn a_plan_accepts_a_snapshot_database_that_names_the_extended_layout() {
    use melt_runtime::native_job_fixture::{serve, FixtureProvider};

    let d = Dirs::new("extend-plan");
    let root = d.dir.clone();
    let base = root.join("base");
    let base_digest = base_layout(&base);
    let spec = |layout: &Path, digest: &str| {
        let r = root.display();
        let limits = "    limits: {cpu_millis: 500, disk_mb: 256}\n";
        format!(
            "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: {r}/v1.sock, token_file: {r}/token, deployment: shop, registry: 'http://127.0.0.1:5000'}}\nruntime:\n  root: {r}/melt\n  cgroup: /sys/fs/cgroup/melt\nsnapshot: {{service: db, before: migrate, pg_bin: /usr/lib/postgresql/16/bin, volume: snaps, volume_dir: {r}/snaps, user: app_admin, database: app, broker_volume: {{volume: pgb, volume_dir: {r}/pgb, main: 6571, maintenance: 6572, staging: 6573}}}}\njobs:\n  - name: migrate\n    image: 127.0.0.1:5000/app:1@sha256:{zero}\n    entrypoint: [/app, migrate]\n    profile: native-service\n    after: [db]\n{limits}services:\n  - name: db\n    image: registry-1.docker.io/library/postgres:16@{digest}\n    layout: {layout}\n    user: postgres\n    entrypoint: [/usr/lib/postgresql/16/bin/postgres]\n    profile: native-service\n    volumes: {{pgdata: /var/lib/postgresql/data}}\n    health: {{kind: tcp, port: 6543}}\n{limits}",
            zero = "0".repeat(64),
            layout = layout.display(),
        )
    };
    // The points of the database's own volume come from the spec. The snapshot tool job's two are named by hand.
    let file = root.join("native.yaml");
    fs::write(&file, spec(&base, &base_digest)).unwrap();
    let out = root.join("extended");
    let mut points = SNAPSHOT_POINTS.to_vec();
    points.extend([
        "--points-from",
        path(&file),
        "--repository",
        "registry-1.docker.io/library/postgres",
    ]);
    let (code, so, se) = extend_layout(&base, &base_digest, &out, &points);
    assert_eq!(code, 0, "{so}{se}");
    let digest = digest_of(&so);
    let held = merged(&out, &digest);
    for p in ["run/snapshot", "run/pg-brokers", "var/lib/postgresql/data"] {
        assert_eq!(held[p].0, tar::EntryType::Directory, "{p}");
    }

    // The operator's registered volumes, and the snapshot's brokers listening.
    for dir in ["melt", "vols", "snaps", "pgb", "pgdata"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    for volume in ["pgdata", "snaps", "pgb"] {
        std::os::unix::fs::symlink(root.join(volume), root.join("vols").join(volume)).unwrap();
    }
    let _brokers = [6571, 6572, 6573]
        .map(|s| UnixListener::bind(root.join(format!("pgb/.s.PGSQL.{s}"))).unwrap());
    fs::write(root.join("token"), "token\n").unwrap();
    let provider = FixtureProvider::new();
    provider.set_profiles(&["native-service"]);
    provider.set_volume_root(&root.join("vols"));
    // The database's readiness probe is served through one declared health endpoint.
    provider.set_relay(&[], &[("pg-health", 6543, &["/"])]);
    serve(&root.join("v1.sock"), std::sync::Arc::new(provider.clone())).unwrap();
    let plan = |layout: &Path, digest: &str| {
        fs::write(&file, spec(layout, digest)).unwrap();
        let o = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
            .args(["deploy", "plan"])
            .arg(&file)
            .env("XDG_CACHE_HOME", root.join("cache"))
            .output()
            .unwrap();
        (
            o.status.code().unwrap(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
        )
    };
    let (code, text) = plan(&out, &digest);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("db: create"), "{text}");
    let composed = root.join("composed");
    let (code, so, se) = build(&[
        "--binary",
        path(hello_binary()),
        "--base-layout",
        path(&base),
        "--base-digest",
        &base_digest,
        "--out",
        path(&composed),
        "--mount-dir",
        "/run/snapshot",
        "--mount-dir",
        "/run/pg-brokers",
        "--mount-dir",
        "/var/lib/postgresql/data",
    ]);
    assert_eq!(code, 0, "{so}{se}");
    let (code, text) = plan(&composed, &digest_of(&so));
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("db: create"), "{text}");
    // The control: the plan reads the layout, and the base lacks the database's own volume point.
    let (code, text) = plan(&base, &base_digest);
    assert_eq!(code, 2, "{text}");
    assert!(
        text.contains("services.db.volumes.pgdata: the layout"),
        "{text}"
    );
    assert!(provider.effects().is_empty(), "{:?}", provider.effects());
}
