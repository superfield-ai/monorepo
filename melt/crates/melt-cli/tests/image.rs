//! `melt image build`: reproducible, non-root, distroless output that `melt deploy` serves on the unprivileged
//! tier. Never skips.

#[path = "../../melt-runtime/tests/support/mod.rs"]
mod support;

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;

use support::*;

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
    let out = Command::new(env!("CARGO_BIN_EXE_melt"))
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
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_melt"));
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
