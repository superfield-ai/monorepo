//! Platform on a host, deployed by `melt deploy` onto melt-runtime: the API edge and its Git worker (one image, the
//! edge starts the worker), and Postgres, each a digest-pinned OCI image, with no Kubernetes and no Docker daemon.
//! The proof is the whole loop an operator runs:
//!
//! 1. `melt deploy` brings up Postgres with an admin password mounted as a file.
//! 2. `melt init-host` creates the application roles and derives their passwords as files.
//! 3. `melt deploy` seeds the schema in a job, then starts Platform with its token and the application role's
//!    password mounted read-only. No secret is in any environment.
//! 4. A real `git` client creates, pushes, and clones through the deployed edge, and the registry row is in the
//!    deployed database.
//! 5. The same release again changes nothing.
//! 6. A broken release fails its health check, and the previous release is back, with its repositories.
//! 7. A good upgrade keeps the repositories on the volume.
//!
//! The test needs root with CAP_SYS_ADMIN and cgroup v2, like the launcher's. It never skips. Postgres is pulled by
//! digest into a runtime root that persists in the target directory (`MELT_DEPLOY_TEST_ROOT` names another), so
//! only the first run downloads it. The `melt` binary is built by this test unless `MELT_BIN` names one.

#[path = "../../melt/crates/melt-runtime/tests/support/mod.rs"]
mod support;

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::IMAGE as POSTGRES;
use melt_runtime::{Digest, Runtime, RuntimeConfig};
use support::*;

const CGROUP: &str = "/sys/fs/cgroup/melt-deploy-test";
const UID: &str = "10001:10001";
const TOKEN: &str = "0123456789abcdef0123456789abcdef-deploy";
const ADMIN_PASSWORD: &str = "deploy-test-admin-password";

fn target_dir() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    exe.ancestors()
        .find(|a| a.file_name().is_some_and(|n| n == "target"))
        .unwrap_or_else(|| panic!("{} is not under a target directory", exe.display()))
        .to_path_buf()
}

fn runtime_root() -> PathBuf {
    std::env::var_os("MELT_DEPLOY_TEST_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| target_dir().join("melt-deploy-test"))
}

/// The `melt` binary, built beside the Platform binary unless the environment names one.
fn melt_binary() -> PathBuf {
    if let Some(p) = std::env::var_os("MELT_BIN") {
        return PathBuf::from(p);
    }
    let platform = PathBuf::from(env!("CARGO_BIN_EXE_superfield-platform"));
    let profile_dir = platform.parent().unwrap().to_path_buf();
    let mut cargo = Command::new(env!("CARGO"));
    cargo
        .args(["build", "--quiet", "-p", "melt-cli", "--bin", "melt"])
        .current_dir(env!("CARGO_MANIFEST_DIR"));
    if profile_dir.file_name().is_some_and(|n| n == "release") {
        cargo.arg("--release");
    }
    assert!(cargo.status().unwrap().success(), "building melt failed");
    profile_dir.join("melt")
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

// ---------------------------------------------------------------------------------------------------------------
// The Platform image, built from this machine's binaries
// ---------------------------------------------------------------------------------------------------------------

/// Every shared library `ldd` names for `bin`, as the path `ldd` prints and the file that path finally reaches.
fn libraries(bin: &Path) -> Vec<(PathBuf, PathBuf)> {
    let out = Command::new("ldd").arg(bin).output().unwrap();
    assert!(out.status.success(), "ldd {} failed", bin.display());
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let l = l.trim();
            let path = match l.split_once("=>") {
                Some((_, rest)) => rest.split_whitespace().next()?,
                None => l.split_whitespace().next()?,
            };
            path.starts_with('/')
                .then(|| (PathBuf::from(path), fs::canonicalize(path).unwrap()))
        })
        .collect()
}

/// Where `/lib/x` is in an image whose `/lib` is a link to `usr/lib`, as the host's own top-level links say.
fn through_top_link(p: &Path) -> PathBuf {
    let mut parts = p.components().skip(1);
    let Some(first) = parts.next() else {
        return p.to_path_buf();
    };
    match fs::read_link(Path::new("/").join(first.as_os_str())) {
        Ok(target) => Path::new("/").join(target).join(parts.collect::<PathBuf>()),
        Err(_) => p.to_path_buf(),
    }
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

/// The image of Platform: the server binary, the Git it runs, a shell, the libraries they load, and a passwd file
/// for the service account. `release` goes into a file of its own layer, so each release has its own digest.
fn platform_image(release: &str) -> Image {
    let platform = PathBuf::from(env!("CARGO_BIN_EXE_superfield-platform"));
    let git = fs::canonicalize(which("git")).unwrap();
    let exec_path = String::from_utf8(
        Command::new(&git)
            .arg("--exec-path")
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let backend = fs::canonicalize(Path::new(exec_path.trim()).join("git-http-backend")).unwrap();
    let sh = fs::canonicalize(which("sh")).unwrap();
    // (host file, path in the image)
    let mut files: Vec<(PathBuf, String)> = vec![
        (platform.clone(), "usr/bin/superfield-platform".into()),
        (git.clone(), "usr/bin/git".into()),
        (backend.clone(), "usr/lib/git-core/git-http-backend".into()),
        (sh.clone(), "usr/bin/sh".into()),
    ];
    // The loader finds a library by the name `ldd` prints, which may be a link to the file.
    let mut links: Vec<(String, String)> = Vec::new();
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    for bin in [&platform, &git, &backend, &sh] {
        for (printed, real) in libraries(bin) {
            if !seen.insert(printed.clone()) {
                continue;
            }
            let real_at = real
                .strip_prefix("/")
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if !files.iter().any(|(_, at)| *at == real_at) {
                files.push((real.clone(), real_at.clone()));
            }
            let by_name = through_top_link(&printed);
            let by_name_at = by_name
                .strip_prefix("/")
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if by_name_at != real_at {
                links.push((by_name_at, format!("/{real_at}")));
            }
        }
    }
    let mut dirs: BTreeSet<String> = links.iter().map(|(at, _)| at.clone()).collect();
    dirs = dirs
        .into_iter()
        .filter_map(|at| {
            Path::new(&at)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
        })
        .collect();
    for (_, at) in &files {
        let mut parent = Path::new(at).parent();
        while let Some(p) = parent.filter(|p| !p.as_os_str().is_empty()) {
            dirs.insert(p.to_string_lossy().into_owned());
            parent = p.parent();
        }
    }
    dirs.insert("etc".into());
    dirs.insert("tmp".into());
    let mut layer: Vec<Entry> = dirs.into_iter().map(|d| Entry::Dir(leak(d))).collect();
    for (host, at) in &files {
        layer.push(file(at, &fs::read(host).unwrap(), 0o755));
    }
    for (at, target) in links {
        layer.push(Entry::Symlink(leak(at), leak(target)));
    }
    // Git's own commands are the one binary under other names.
    for name in ["git-upload-pack", "git-receive-pack"] {
        layer.push(Entry::Symlink(
            leak(format!("usr/lib/git-core/{name}")),
            "/usr/bin/git",
        ));
    }
    // The loader and the libraries sit under /usr. A merged-/usr host names them through /lib and /lib64.
    for top in ["lib", "lib64", "bin", "sbin"] {
        if let Ok(target) = fs::read_link(Path::new("/").join(top)) {
            layer.push(Entry::Symlink(
                leak(top.to_string()),
                leak(target.to_string_lossy().into_owned()),
            ));
        }
    }
    layer.push(file(
        "etc/passwd",
        b"root:x:0:0:root:/root:/bin/false\nplatform:x:10001:10001::/tmp:/bin/false\n",
        0o644,
    ));
    layer.push(file("etc/group", b"root:x:0:\nplatform:x:10001:\n", 0o644));
    let mut image = Image::new(vec![
        layer,
        vec![file("etc/platform-release", release.as_bytes(), 0o644)],
    ]);
    image.entrypoint = vec!["/usr/bin/superfield-platform".into()];
    image.env = vec!["PATH=/usr/bin:/bin".into()];
    image
}

fn which(name: &str) -> PathBuf {
    std::env::var("PATH")
        .unwrap()
        .split(':')
        .map(|d| Path::new(d).join(name))
        .find(|p| p.is_file())
        .unwrap_or_else(|| panic!("{name} is not on the PATH"))
}

// ---------------------------------------------------------------------------------------------------------------
// The host
// ---------------------------------------------------------------------------------------------------------------

struct Host {
    melt: PathBuf,
    root: PathBuf,
    scratch: TempDir,
    layout: TempDir,
    db_port: u16,
    edge_port: u16,
    spec_file: PathBuf,
}

struct Out {
    code: i32,
    text: String,
}

impl Host {
    fn new() -> Host {
        require_root();
        let root = runtime_root();
        // What a crashed run left behind: stop it through the runtime, then forget its state. The image store stays.
        if root.exists() {
            if let Ok(rt) = Runtime::open(RuntimeConfig {
                root: root.clone(),
                cgroup_root: PathBuf::from(CGROUP),
            }) {
                for name in ["platform", "db"] {
                    let _ = rt.stop(name);
                }
            }
            for d in ["services", "deploy", "volumes", "secrets", "containers"] {
                let _ = fs::remove_dir_all(root.join(d));
            }
        }
        let scratch = TempDir::new("deploy-scratch");
        let spec_file = scratch.path().join("deploy.yaml");
        Host {
            melt: melt_binary(),
            root,
            layout: TempDir::new("deploy-layout"),
            scratch,
            db_port: free_port(),
            edge_port: free_port(),
            spec_file,
        }
    }

    fn secret(&self, name: &str, text: &str) -> PathBuf {
        let p = self.scratch.path().join(name);
        fs::write(&p, text).unwrap();
        p
    }

    fn melt(&self, args: &[&str], stdin: &str) -> Out {
        let mut child = Command::new(&self.melt)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        Out {
            code: out.status.code().unwrap(),
            text: format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        }
    }

    fn deploy(&self, spec: &str) -> Out {
        fs::write(&self.spec_file, spec).unwrap();
        self.melt(&["deploy", self.spec_file.to_str().unwrap()], "")
    }

    fn status(&self, spec: &str) -> Out {
        fs::write(&self.spec_file, spec).unwrap();
        self.melt(&["deploy", "status", self.spec_file.to_str().unwrap()], "")
    }

    fn stop(&self, spec: &str) {
        fs::write(&self.spec_file, spec).unwrap();
        self.melt(&["deploy", "stop", self.spec_file.to_str().unwrap()], "");
    }

    /// `(health, pid, current digest)` of one service from `melt deploy status`.
    fn service(&self, spec: &str, name: &str) -> (String, String, String) {
        let out = self.status(spec);
        let line = out
            .text
            .lines()
            .find(|l| l.starts_with(&format!("{name} ")))
            .unwrap_or_else(|| panic!("no status for {name}: {}", out.text));
        let field = |k: &str| {
            line.split_whitespace()
                .find_map(|w| w.strip_prefix(&format!("{k}=")))
                .unwrap()
                .to_string()
        };
        let health = line.split_whitespace().nth(1).unwrap().to_string();
        (health, field("pid"), field("current"))
    }

    fn db_options(&self, user: &str, password: &str, database: &str) -> ConnectOptions {
        ConnectOptions {
            host: "127.0.0.1".into(),
            port: self.db_port,
            user: user.into(),
            password: Redacted::new(password.into()),
            database: database.into(),
            timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        }
    }

    fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.edge_port)
    }

    // The deploy specs.

    fn head(&self, release: &str) -> String {
        format!(
            "release: {release}\nruntime:\n  root: {}\n  cgroup: {CGROUP}\n",
            self.root.display()
        )
    }

    fn db_service(&self, admin: &Path) -> String {
        let port = self.db_port;
        format!(
            "  - name: db\n    image: {POSTGRES}\n    network: host\n    read_only_root: false\n    stop_grace_secs: 30\n    args: [postgres, -c, 'listen_addresses=127.0.0.1', -c, 'port={port}']\n    env:\n      PGPORT: '{port}'\n      POSTGRES_PASSWORD_FILE: /run/secrets/admin-password\n      POSTGRES_INITDB_ARGS: --auth-host=scram-sha-256\n    secrets: {{admin-password: {}}}\n    volumes: {{data: /var/lib/postgresql/data}}\n    health: {{kind: pg, port: {port}, user: postgres, database: postgres, password_secret: admin-password, deadline_secs: 240}}\n",
            admin.display()
        )
    }

    /// The database settings of a Platform process: the settings are plain, the password is a file.
    fn db_env(&self, user: &str, password_file: &str) -> String {
        format!(
            "      PLATFORM_DB_HOST: 127.0.0.1\n      PLATFORM_DB_PORT: '{}'\n      PLATFORM_DB_USER: {user}\n      PLATFORM_DB_NAME: superfield_app\n      PLATFORM_DB_PASSWORD_FILE: {password_file}\n",
            self.db_port
        )
    }

    fn platform_entry(&self, name: &str, digest: &Digest, body: &str) -> String {
        format!(
            "  - name: {name}\n    image: platform@{digest}\n    layout: {}\n    user: '{UID}'\n    network: host\n{body}",
            self.layout.path().display()
        )
    }

    fn seed_job(&self, digest: &Digest, admin: &Path) -> String {
        self.platform_entry(
            "seed",
            digest,
            &format!(
                "    args: [seed]\n    timeout_secs: 120\n    env:\n      HOME: /tmp\n{}    secrets: {{admin-password: {}}}\n",
                self.db_env("postgres", "/run/secrets/admin-password"),
                admin.display()
            ),
        )
    }

    fn edge(&self, digest: &Digest, app_password: &Path, token: &Path, extra_env: &str) -> String {
        self.platform_entry(
            "platform",
            digest,
            &format!(
                "    env:\n      HOME: /tmp\n      PLATFORM_BIND: 127.0.0.1:{}\n      PLATFORM_DATA_DIR: /data\n      PLATFORM_TOKEN_FILE: /run/secrets/token\n{}{extra_env}    secrets: {{token: {}, db-password: {}}}\n    volumes: {{data: /data}}\n    health: {{kind: http, port: {}, path: /health, deadline_secs: 60}}\n    stop_grace_secs: 5\n",
                self.edge_port,
                self.db_env("app_rw", "/run/secrets/db-password"),
                token.display(),
                app_password.display(),
                self.edge_port
            ),
        )
    }

    fn spec(&self, release: &str, jobs: &str, services: &[String]) -> String {
        let jobs = if jobs.is_empty() {
            String::new()
        } else {
            format!("jobs:\n{jobs}")
        };
        format!(
            "{}{jobs}services:\n{}",
            self.head(release),
            services.concat()
        )
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        // Whatever the test left running goes, so the next run starts clean.
        if let Ok(rt) = Runtime::open(RuntimeConfig {
            root: self.root.clone(),
            cgroup_root: PathBuf::from(CGROUP),
        }) {
            for name in ["platform", "db"] {
                let _ = rt.stop(name);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Talking to the deployed edge
// ---------------------------------------------------------------------------------------------------------------

fn request(port: u16, method: &str, path: &str, bearer: &str, body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let auth = if bearer.is_empty() {
        String::new()
    } else {
        format!("Authorization: Bearer {bearer}\r\n")
    };
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    let status = raw
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let body = raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    (status, body.to_string())
}

fn git(dir: &Path, token: &str, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-c")
        .arg(format!("http.extraHeader=Authorization: Bearer {token}"))
        .args([
            "-c",
            "user.email=deploy@example.com",
            "-c",
            "user.name=Deploy",
        ])
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Mint an agent token, create a repository, push one commit, and clone it back. Returns the agent's token.
fn push_and_clone(base: &str, port: u16, work: &Path, repo: &str, text: &str) -> String {
    let (status, body) = request(
        port,
        "POST",
        "/v1/tokens",
        TOKEN,
        r#"{"sub":"deploy","scopes":["repo:create","git:read","git:write"]}"#,
    );
    assert!((200..300).contains(&status), "mint: {status} {body}");
    let doc: serde_json::Value = serde_json::from_str(&body).unwrap();
    let agent = doc["token"].as_str().unwrap().to_string();
    let (status, body) = request(
        port,
        "POST",
        "/v1/repos",
        &agent,
        &format!(r#"{{"owner":"acme","name":"{repo}"}}"#),
    );
    assert!(
        (200..300).contains(&status),
        "create {repo}: {status} {body}"
    );
    let url = format!("{base}/git/acme/{repo}.git");
    let mine = work.join(format!("{repo}-work"));
    git(
        work,
        &agent,
        &["clone", "--quiet", &url, mine.to_str().unwrap()],
    );
    fs::write(mine.join("README.md"), text).unwrap();
    git(&mine, &agent, &["add", "README.md"]);
    git(&mine, &agent, &["commit", "--quiet", "-m", "first"]);
    git(&mine, &agent, &["push", "--quiet", "origin", "HEAD:main"]);
    clone_and_read(base, work, &agent, repo, &format!("{repo}-copy"), text);
    agent
}

fn clone_and_read(base: &str, work: &Path, agent: &str, repo: &str, into: &str, text: &str) {
    let copy = work.join(into);
    let _ = fs::remove_dir_all(&copy);
    git(
        work,
        agent,
        &[
            "clone",
            "--quiet",
            &format!("{base}/git/acme/{repo}.git"),
            copy.to_str().unwrap(),
        ],
    );
    assert_eq!(fs::read_to_string(copy.join("README.md")).unwrap(), text);
}

fn wait_for_health(port: u16) {
    for _ in 0..100 {
        if request(port, "GET", "/health", "", "").0 == 200 {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("the deployed edge never answered /health");
}

#[test]
fn platform_deploys_serves_git_rolls_back_a_bad_release_and_upgrades_on_melt_runtime() {
    let h = Host::new();
    let work = TempDir::new("deploy-work");
    let admin = h.secret("admin-password", ADMIN_PASSWORD);
    let token = h.secret("platform-token", TOKEN);

    // 1. Postgres, as a digest-pinned image with its admin password mounted as a file.
    let db_only = h.spec("host-1", "", &[h.db_service(&admin)]);
    let run = h.deploy(&db_only);
    assert_eq!(run.code, 0, "{}", run.text);
    let (state, db_pid, _) = h.service(&db_only, "db");
    assert_eq!(state, "healthy");

    // 2. init-host makes the roles and the password files.
    let secrets = h.scratch.path().join("init-host");
    let init = h.melt(
        &[
            "init-host",
            "--port",
            &h.db_port.to_string(),
            "--out",
            secrets.to_str().unwrap(),
            "--generate",
        ],
        &format!("{ADMIN_PASSWORD}\n"),
    );
    assert_eq!(init.code, 0, "{}", init.text);
    let app_password = secrets.join("db/app_rw.password");
    assert!(app_password.is_file());

    // 3. The release: a seed job, then the edge. The database is unchanged, so it is left alone.
    let image1 = write_image(h.layout.path(), &platform_image("1")).digest;
    let release = |name: &str, digest: &Digest, env: &str| {
        h.spec(
            name,
            &h.seed_job(digest, &admin),
            &[
                h.db_service(&admin),
                h.edge(digest, &app_password, &token, env),
            ],
        )
    };
    let r1 = release("platform-1", &image1, "");
    let run = h.deploy(&r1);
    assert_eq!(run.code, 0, "{}", run.text);
    assert!(run.text.contains("job seed: done"), "{}", run.text);
    assert!(
        !run.text.contains("db: will deploy"),
        "the database was redeployed: {}",
        run.text
    );
    assert!(
        run.text.contains("release platform-1 is running"),
        "{}",
        run.text
    );
    let (state, edge_pid, current) = h.service(&r1, "platform");
    assert_eq!(
        (state.as_str(), current.as_str()),
        ("healthy", image1.to_string().as_str())
    );
    assert_eq!(h.service(&r1, "db").1, db_pid, "the database restarted");

    // No secret is in the edge's environment, and it runs as the service account.
    let environ = fs::read(format!("/proc/{edge_pid}/environ")).unwrap();
    let environ = String::from_utf8_lossy(&environ).into_owned();
    assert!(!environ.contains(TOKEN), "the token is in the environment");
    assert!(
        environ.contains("PLATFORM_TOKEN_FILE=/run/secrets/token"),
        "{environ}"
    );
    let app_text = fs::read_to_string(&app_password).unwrap();
    assert!(
        !environ.contains(app_text.trim()),
        "the database password is in the environment"
    );
    let status = fs::read_to_string(format!("/proc/{edge_pid}/status")).unwrap();
    assert!(
        status
            .lines()
            .any(|l| l.starts_with("Uid:") && l.split_whitespace().nth(1) == Some("10001")),
        "{status}"
    );

    // 4. Git through the deployed edge, and the registry row in the deployed database.
    wait_for_health(h.edge_port);
    let agent = push_and_clone(&h.base(), h.edge_port, work.path(), "blank", "first\n");
    let mut conn =
        Connection::connect(&h.db_options("postgres", ADMIN_PASSWORD, "superfield_app")).unwrap();
    let rows = conn
        .query(
            "select owner, name from repos where name = $1",
            &[Some("blank")],
        )
        .unwrap();
    assert_eq!(
        rows.rows,
        vec![vec![Some("acme".to_string()), Some("blank".to_string())]]
    );

    // 5. The same release again changes nothing.
    let again = h.deploy(&r1);
    assert_eq!(again.code, 0, "{}", again.text);
    assert!(again.text.contains("nothing to change"), "{}", again.text);
    assert!(
        !again.text.contains("job seed"),
        "the seed job ran again: {}",
        again.text
    );
    assert_eq!(h.service(&r1, "platform").1, edge_pid);
    assert_eq!(h.service(&r1, "db").1, db_pid);

    // 6. A release whose server cannot start never becomes healthy, so the old one is put back.
    let image2 = write_image(h.layout.path(), &platform_image("2")).digest;
    let broken = release(
        "platform-2-broken",
        &image2,
        "      PLATFORM_PAIRING_TTL_SECS: not-a-number\n",
    );
    let run = h.deploy(&broken);
    assert_eq!(run.code, 1, "{}", run.text);
    assert!(
        run.text.contains("platform: rolled back to"),
        "{}",
        run.text
    );
    assert!(
        run.text.contains("release platform-1 is back in place"),
        "{}",
        run.text
    );
    let (state, _, current) = h.service(&r1, "platform");
    assert_eq!(
        (state.as_str(), current.as_str()),
        ("healthy", image1.to_string().as_str())
    );
    wait_for_health(h.edge_port);
    // The repositories were on the volume, so the old release still has them.
    clone_and_read(
        &h.base(),
        work.path(),
        &agent,
        "blank",
        "blank-after-rollback",
        "first\n",
    );
    let log = fs::read_to_string(h.root.join("deploy/deployments.jsonl")).unwrap();
    assert!(log.lines().last().unwrap().contains("rolled-back"), "{log}");

    // 7. The same upgrade without the fault goes through, and the data stays.
    let good = release("platform-2", &image2, "");
    let run = h.deploy(&good);
    assert_eq!(run.code, 0, "{}", run.text);
    let (state, _, current) = h.service(&good, "platform");
    assert_eq!(
        (state.as_str(), current.as_str()),
        ("healthy", image2.to_string().as_str())
    );
    wait_for_health(h.edge_port);
    clone_and_read(
        &h.base(),
        work.path(),
        &agent,
        "blank",
        "blank-after-upgrade",
        "first\n",
    );
    push_and_clone(&h.base(), h.edge_port, work.path(), "second", "second\n");

    h.stop(&good);
}
