//! The `melt deploy` harness that the deploy test and the Stage 3 acceptance test share: a Platform image built
//! from this machine's binaries, a run directory, Postgres from melt-runtime's `testpg`, and the deploy specs.
//! Each test file includes this module by path and calls the one `Host` it needs.
//!
//! What a run starts does not die with the test on its own: `melt deploy` exits and its services keep running. So
//! every run lives in `<runs>/<pid>-<n>`, and melt-runtime's `testreap` ties the run to the test process. A
//! watchdog kills every process that names a run of this process, and removes its directory, once the test process
//! is gone by any means, `SIGKILL` included. A test process that starts sweeps the runs of dead ones first.
//!
//! The deploy test runs the API edge over plain HTTP on loopback. `Host::new_tls` runs the same edge over TLS with
//! a throwaway authority the run makes, so the Stage 3 acceptance test reaches the deployed edge the way a client
//! does, through the certificate the edge serves.

// Each test file compiles this module on its own and uses part of it.
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::common::acceptance::{loopback_only, Db, Log, Target};
use crate::support::*;
use melt_core::Redacted;
use melt_pg::ConnectOptions;
use melt_runtime::testpg::{TestPg, USER as PG_USER};
use melt_runtime::testreap;
use melt_runtime::{Digest, TIER_CAP};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// melt-cli's real CCSD for tests: core behind its daemon socket and the real Postgres broker, in this test process
/// (feature melt-deploy-db-password-via-lease). Shared by path, so Platform's harness copies none of it.
#[path = "../../../melt/crates/melt-cli/tests/support_ccsd/mod.rs"]
pub mod support_ccsd;

pub const CGROUP: &str = "/sys/fs/cgroup/melt-deploy-test";

/// The number in every broker endpoint's socket name, `.s.PGSQL.<n>`. No TCP port is opened, and never 5432.
pub const BROKER_SOCKET: u16 = 6561;
/// The database every Platform workload of a run reaches.
pub const APP_DB: &str = "superfield_app";
/// The role the Platform edge connects as.
pub const APP_ROLE: &str = "app_rw";
pub const TOKEN: &str = "0123456789abcdef0123456789abcdef-deploy";

pub fn target_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("CARGO_TARGET_DIR") {
        return PathBuf::from(dir);
    }
    let exe = std::env::current_exe().unwrap();
    exe.ancestors()
        .find(|a| {
            a.file_name()
                .is_some_and(|n| n == "target" || n.to_string_lossy().starts_with("target"))
        })
        .unwrap_or_else(|| panic!("{} is not under a target directory", exe.display()))
        .to_path_buf()
}

/// Names another runs directory, under this build's target directory. The reaper tests give their child test
/// processes one of their own, so no other test process sweeps it while they look.
pub const RUNS_ENV: &str = "PLATFORM_DEPLOY_TEST_RUNS";

/// Where each run keeps its runtime root, layer cache, and scratch files, one directory per `Host`, named
/// `<pid>-<n>` after the test process.
pub fn runs_dir() -> PathBuf {
    let target = target_dir();
    match std::env::var_os(RUNS_ENV) {
        Some(d) => {
            let d = PathBuf::from(d);
            assert!(
                d.starts_with(&target),
                "{RUNS_ENV} must be under the target directory {}, not {}",
                target.display(),
                d.display()
            );
            d
        }
        None => target.join("melt-deploy-test"),
    }
}

/// Make `base` ready for this process's runs: what dead test processes left there is stopped, reaped, and
/// removed, and a watchdog will reap this process's own runs once it is gone. Only `base` is touched.
pub fn prepare_runs(melt: &Path, base: &Path) {
    fs::create_dir_all(base).unwrap();
    testreap::sweep(base, |run| stop_run(melt, run));
    testreap::guard(base);
}

/// The `melt` binary, built beside the Platform binary unless the environment names one.
pub fn melt_binary() -> PathBuf {
    if let Some(p) = std::env::var_os("MELT_BIN") {
        return PathBuf::from(p);
    }
    let platform = PathBuf::from(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    );
    let profile_dir = platform.parent().unwrap().to_path_buf();
    let mut cargo = Command::new(env!("CARGO"));
    cargo
        .args(["build", "--quiet", "-p", "melt-cli", "--bin", "melt"])
        .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak());
    if profile_dir.file_name().is_some_and(|n| n == "release") {
        cargo.arg("--release");
    }
    assert!(cargo.status().unwrap().success(), "building melt failed");
    profile_dir.join("melt")
}

/// A loopback port this test owns for as long as it holds the lease.
///
/// A port that is found free and then released belongs to nobody. The edge binds its port seconds later,
/// through `melt deploy`, which leaves time for another test's `bind(0)`, a client's outgoing connection, or
/// another run on the host to take it. The edge then dies with `AddrInUse` while a TCP health probe that
/// reaches the thief passes. So the lease takes the port from two places no one else draws from. It lies below
/// the kernel's ephemeral range, which `bind(0)` and outgoing connections use. It holds an exclusive `flock` on
/// a per-port file, which every other lease in any process on this host respects until this one drops.
pub struct PortLease {
    pub port: u16,
    _lock: fs::File,
}

/// The first port of the kernel's ephemeral range.
pub fn ephemeral_start() -> u16 {
    fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
        .ok()
        .and_then(|t| t.split_whitespace().next().and_then(|n| n.parse().ok()))
        .unwrap_or(32768)
}

/// Lease a loopback port that is free now, outside the ephemeral range, and held by no other lease.
pub fn lease_port() -> PortLease {
    use std::os::unix::io::AsRawFd;
    const SPAN: u32 = 8000;
    let top = ephemeral_start() as u32;
    assert!(
        top > SPAN + 1024,
        "no port range below the ephemeral range {top}"
    );
    let low = top - SPAN;
    let dir = std::env::temp_dir().join("superfield-platform-test-ports");
    fs::create_dir_all(&dir).unwrap();
    // Each lease starts at its own point, so concurrent tests rarely probe the same port.
    static LEASES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let n = LEASES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let start = nanos
        .wrapping_mul(2654435761)
        .wrapping_add(std::process::id().wrapping_mul(40503))
        .wrapping_add(n.wrapping_mul(7919));
    for i in 0..SPAN {
        let port = (low + (start.wrapping_add(i) % SPAN)) as u16;
        let Ok(file) = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join(port.to_string()))
        else {
            continue;
        };
        // SAFETY: flock on an open descriptor this function owns.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            continue;
        }
        // Something outside the tests may already listen here.
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_err() {
            continue;
        }
        return PortLease { port, _lock: file };
    }
    panic!("no free loopback port in {low}..{top}");
}

// ---------------------------------------------------------------------------------------------------------------
// The Platform image, built from this machine's binaries
// ---------------------------------------------------------------------------------------------------------------

/// Every shared library `ldd` names for `bin`, as the path `ldd` prints and the file that path finally reaches.
pub fn libraries(bin: &Path) -> Vec<(PathBuf, PathBuf)> {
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
pub fn through_top_link(p: &Path) -> PathBuf {
    let mut parts = p.components().skip(1);
    let Some(first) = parts.next() else {
        return p.to_path_buf();
    };
    match fs::read_link(Path::new("/").join(first.as_os_str())) {
        Ok(target) => Path::new("/").join(target).join(parts.collect::<PathBuf>()),
        Err(_) => p.to_path_buf(),
    }
}

/// The target of a link at `at` to the file at `to`, both image paths without the leading `/`, written relative
/// to the link's directory, the way distribution images write theirs. An absolute target would name the host's
/// file on a launcher tier with no mount namespace.
pub fn relative_link(at: &str, to: &str) -> String {
    let from: Vec<&str> = Path::new(at)
        .parent()
        .map(|p| p.iter().map(|c| c.to_str().unwrap()).collect())
        .unwrap_or_default();
    let to: Vec<&str> = Path::new(to).iter().map(|c| c.to_str().unwrap()).collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<&str> = vec![".."; from.len() - common];
    parts.extend(&to[common..]);
    parts.join("/")
}

pub fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

/// The image of Platform: the server binary, the Git it runs, a shell, the libraries they load, and a passwd file
/// for the service account. `release` goes into a file of its own layer, so each release has its own digest.
pub fn platform_image(release: &str) -> Image {
    let platform = PathBuf::from(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    );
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
                let target = relative_link(&by_name_at, &real_at);
                links.push((by_name_at, target));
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
        let at = format!("usr/lib/git-core/{name}");
        let target = relative_link(&at, "usr/bin/git");
        layer.push(Entry::Symlink(leak(at), leak(target)));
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

pub fn which(name: &str) -> PathBuf {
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

pub struct Host {
    pub melt: PathBuf,
    /// This run's directory: the runtime root, the layer cache, the image layout, and the scratch files.
    pub dir: PathBuf,
    pub root: PathBuf,
    pub scratch: PathBuf,
    pub layout: PathBuf,
    pub pg: TestPg,
    pub edge_port: u16,
    /// Keeps `edge_port` ours until the run ends.
    pub edge_lease: PortLease,
    pub spec_file: PathBuf,
    /// The edge's certificate, when the run serves TLS.
    pub tls: Option<Tls>,
    /// CCSD holding every role password and one broker per database workload, once [`init_host`] ran.
    pub ccsd: OnceLock<Brokers>,
}

/// The throwaway authority of one run, and the server certificate it signs for the loopback address.
pub struct Tls {
    /// The authority's certificate, which a client trusts.
    pub ca: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
}

/// A fresh authority and a server certificate for `localhost` and `127.0.0.1`, written into `dir`. The key file
/// is created 0600, the way `git_tls` writes its own.
pub fn throwaway_tls(dir: &Path) -> Tls {
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.distinguished_name
        .push(DnType::CommonName, "platform-deploy-test-ca");
    ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca_key = KeyPair::generate().unwrap();
    let ca_pem = ca.self_signed(&ca_key).unwrap().pem();
    let issuer = Issuer::new(ca, ca_key);
    let mut params =
        CertificateParams::new(vec!["localhost".to_string(), "127.0.0.1".to_string()]).unwrap();
    params
        .distinguished_name
        .push(DnType::CommonName, "platform-deploy-test-edge");
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.use_authority_key_identifier_extension = true;
    let key = KeyPair::generate().unwrap();
    let cert = params.signed_by(&key, &issuer).unwrap();
    let tls = Tls {
        ca: dir.join("ca.pem"),
        cert: dir.join("edge.crt"),
        key: dir.join("edge.key"),
    };
    fs::write(&tls.ca, ca_pem).unwrap();
    fs::write(&tls.cert, cert.pem()).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tls.key)
        .and_then(|mut f| f.write_all(key.serialize_pem().as_bytes()))
        .unwrap();
    tls
}

pub struct Out {
    pub code: i32,
    pub text: String,
}

impl Host {
    /// The deploy test's edge: plain HTTP on loopback.
    pub fn new() -> Host {
        Host::start(false)
    }

    /// The Stage 3 edge: the same release over TLS on loopback, with a certificate this run makes.
    pub fn new_tls() -> Host {
        Host::start(true)
    }

    fn start(tls: bool) -> Host {
        let base = runs_dir();
        let melt = melt_binary();
        prepare_runs(&melt, &base);
        // One directory per Host: tests in one binary share a process, so the pid alone would collide.
        static RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = base.join(format!("{}-{seq}", std::process::id()));
        remove_run(&dir);
        for d in ["scratch", "layout", "cache", "work"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        let pg = TestPg::start().unwrap_or_else(|e| {
            panic!("the deploy test needs Postgres from melt-runtime's testpg, which did not start: {e}")
        });
        let edge_lease = lease_port();
        let mut h = Host {
            melt,
            root: dir.join("runtime"),
            scratch: dir.join("scratch"),
            layout: dir.join("layout"),
            spec_file: dir.join("deploy.yaml"),
            dir,
            pg,
            edge_port: edge_lease.port,
            edge_lease,
            tls: None,
            ccsd: OnceLock::new(),
        };
        if tls {
            h.tls = Some(throwaway_tls(&h.scratch));
        }
        h.require_unprivileged_tier();
        h
    }

    /// Fail by name when this host cannot run the unprivileged tier. `melt` runs its own tier probe here, the way
    /// `melt deploy` does, before anything is deployed. The test never skips.
    pub fn require_unprivileged_tier(&self) {
        let probe = self.dir.join("probe.yaml");
        fs::write(
            &probe,
            format!(
                "{}services:\n  - name: probe\n    image: probe@sha256:{}\n    health: {{kind: tcp, port: 1}}\n",
                self.head("probe"),
                "0".repeat(64)
            ),
        )
        .unwrap();
        let out = self.melt(&["deploy", "status", probe.to_str().unwrap()], "");
        assert!(
            out.code == 0 && out.text.contains("launcher tier: unprivileged"),
            "the deploy test needs melt-runtime's unprivileged tier (Landlock ABI 4 and a seccomp filter), and this \
             host cannot give it. It cannot be skipped. melt said: {}",
            out.text
        );
        let _ = fs::remove_file(probe);
    }

    pub fn secret(&self, name: &str, text: &str) -> PathBuf {
        let p = self.scratch.join(name);
        fs::write(&p, text).unwrap();
        p
    }

    pub fn melt(&self, args: &[&str], stdin: &str) -> Out {
        melt_in(&self.melt, &self.dir, args, stdin)
    }

    pub fn deploy(&self, spec: &str) -> Out {
        fs::write(&self.spec_file, spec).unwrap();
        self.melt(&["deploy", self.spec_file.to_str().unwrap()], "")
    }

    pub fn status(&self, spec: &str) -> Out {
        fs::write(&self.spec_file, spec).unwrap();
        self.melt(&["deploy", "status", self.spec_file.to_str().unwrap()], "")
    }

    pub fn stop(&self, spec: &str) {
        fs::write(&self.spec_file, spec).unwrap();
        self.melt(&["deploy", "stop", self.spec_file.to_str().unwrap()], "");
    }

    /// `(health, pid, current digest)` of one service from `melt deploy status`, which must be on the
    /// unprivileged tier.
    pub fn service(&self, spec: &str, name: &str) -> (String, String, String) {
        let out = self.status(spec);
        let line = out
            .text
            .lines()
            .find(|l| l.starts_with(&format!("{name} ")))
            .unwrap_or_else(|| panic!("no status for {name}: {}", out.text));
        assert!(
            line.contains("tier=unprivileged"),
            "{name} is not on the unprivileged tier: {}",
            out.text
        );
        let field = |k: &str| {
            line.split_whitespace()
                .find_map(|w| w.strip_prefix(&format!("{k}=")))
                .unwrap()
                .to_string()
        };
        let health = line.split_whitespace().nth(1).unwrap().to_string();
        (health, field("pid"), field("current"))
    }

    pub fn db_options(&self, database: &str) -> ConnectOptions {
        ConnectOptions {
            host: self.pg.host.into(),
            port: self.pg.port,
            user: PG_USER.into(),
            password: Redacted::new(self.pg.password.clone()),
            database: database.into(),
            timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
            statement_timeout: None,
        }
    }

    /// The edge's origin: `https` when the run serves TLS.
    pub fn base(&self) -> String {
        let scheme = if self.tls.is_some() { "https" } else { "http" };
        format!("{scheme}://127.0.0.1:{}", self.edge_port)
    }

    // The deploy specs.

    pub fn head(&self, release: &str) -> String {
        format!(
            "release: {release}\nruntime:\n  root: {}\n  cgroup: {CGROUP}\n",
            self.root.display()
        )
    }

    /// The `database` block of the Platform workload `name`: it connects as `role` through its own CCSD Postgres
    /// broker, and `melt deploy` sets melt-pg's `MELT_DB_*` from it and mounts that endpoint alone. No password is a
    /// file, a mount, or an environment variable (melt's `docs/design/deploy.md`, "Database passwords").
    pub fn database(&self, name: &str, role: &str) -> String {
        let endpoint = self.brokers().endpoint(name, role, APP_DB);
        format!(
            "    database: {{role: {role}, name: {APP_DB}, endpoint: {}, socket: {BROKER_SOCKET}}}\n",
            endpoint.display()
        )
    }

    /// The run's CCSD and brokers. [`init_host`] starts them.
    pub fn brokers(&self) -> &Brokers {
        self.ccsd
            .get()
            .expect("init_host starts CCSD before a database workload is named")
    }

    /// One Platform workload. The tier lets it reach the TCP ports it declares: the database's.
    pub fn platform_entry(&self, name: &str, digest: &Digest, body: &str) -> String {
        self.platform_entry_ports(name, digest, body, &[])
    }

    /// As [`Host::platform_entry`], and the tier also lets the workload connect to `extra_ports`. The tier allows
    /// only the ports a spec names, so a workload that calls another local server, such as a model provider,
    /// names that port here.
    pub fn platform_entry_ports(
        &self,
        name: &str,
        digest: &Digest,
        body: &str,
        extra_ports: &[u16],
    ) -> String {
        let mut ports = vec![self.pg.port];
        ports.extend_from_slice(extra_ports);
        let ports: Vec<String> = ports.iter().map(u16::to_string).collect();
        format!(
            "  - name: {name}\n    image: platform@{digest}\n    layout: {}\n    network: host\n    ports: [{}]\n{body}",
            self.layout.display(),
            ports.join(", ")
        )
    }

    /// The seed job: the schema, as the admin role, through its own broker.
    pub fn seed_job(&self, digest: &Digest) -> String {
        self.platform_entry(
            "seed",
            digest,
            &format!(
                // Let melt deploy use its job completion deadline. The seed command's own Postgres client
                // deadline is the load-sensitive guard; this test must not add a shorter wall-clock limit.
                "    args: [seed]\n{}",
                self.database("seed", PG_USER)
            ),
        )
    }

    pub fn edge(&self, digest: &Digest, token: &Path, extra_env: &str) -> String {
        self.edge_named("platform", self.edge_port, digest, token, extra_env, &[])
    }

    /// One Platform edge named `name`, listening on `port`, with its data volume. `extra_env` lines go into its
    /// environment and `extra_secrets` (name, host file) become `/run/secrets/<name>`. The database, token, and
    /// TLS settings are the same for every edge of this run. Two edges of one run may share the database, each
    /// through its own broker endpoint.
    pub fn edge_named(
        &self,
        name: &str,
        port: u16,
        digest: &Digest,
        token: &Path,
        extra_env: &str,
        extra_secrets: &[(&str, &Path)],
    ) -> String {
        self.edge_with_ports(name, port, digest, token, extra_env, extra_secrets, &[])
    }

    /// As [`Host::edge_named`], and the edge may also connect to `extra_ports`, such as a local model provider.
    #[allow(clippy::too_many_arguments)]
    pub fn edge_with_ports(
        &self,
        name: &str,
        port: u16,
        digest: &Digest,
        token: &Path,
        extra_env: &str,
        extra_secrets: &[(&str, &Path)],
        extra_ports: &[u16],
    ) -> String {
        // With TLS the certificate and its key are two more mounted secrets. The probe then checks the port with
        // a TCP connect, because it does not speak TLS.
        let (tls_env, mut secrets, health) = match &self.tls {
            Some(t) => (
                "      PLATFORM_TLS_CERT: /run/secrets/tls-cert\n      PLATFORM_TLS_KEY: /run/secrets/tls-key\n".to_string(),
                format!(", tls-cert: {}, tls-key: {}", t.cert.display(), t.key.display()),
                format!("{{kind: tcp, port: {port}, deadline_secs: 60}}"),
            ),
            None => (
                String::new(),
                String::new(),
                format!("{{kind: http, port: {port}, path: /health, deadline_secs: 60}}"),
            ),
        };
        for (secret, file) in extra_secrets {
            secrets.push_str(&format!(", {secret}: {}", file.display()));
        }
        self.platform_entry_ports(
            name,
            digest,
            &format!(
                "    env:\n      PLATFORM_BIND: 127.0.0.1:{port}\n      PLATFORM_DATA_DIR: /data\n      PLATFORM_TOKEN_FILE: /run/secrets/token\n{tls_env}{extra_env}    secrets: {{token: {}{secrets}}}\n{}    volumes: {{data: /data}}\n    health: {health}\n    stop_grace_secs: 5\n",
                token.display(),
                self.database(name, APP_ROLE),
            ),
            extra_ports,
        )
    }

    /// The `prices load` job: it loads the price file `prices` into the database as the admin role through its own
    /// broker, the way the seed job runs. The file is a secret, so the job reads it at `/run/secrets/prices`.
    pub fn prices_job(&self, digest: &Digest, prices: &Path) -> String {
        self.platform_entry(
            "prices",
            digest,
            &format!(
                "    args: [prices, load, /run/secrets/prices]\n    secrets: {{prices: {}}}\n{}",
                prices.display(),
                self.database("prices", PG_USER)
            ),
        )
    }

    /// The host directory of `service`'s data volume. Melt creates it on the first deploy and keeps its contents
    /// across releases, so a test can place files in it before a deploy.
    pub fn data_volume(&self, service: &str) -> PathBuf {
        self.root.join("volumes").join(service).join("data")
    }

    /// The Platform at `port` as a client sees it: https with this run's authority, the bootstrap token, the
    /// superuser's database, and every container log of `service` that ran this image.
    pub fn target(&self, service: &str, port: u16, digest: &Digest) -> Target {
        let tls = self
            .tls
            .as_ref()
            .expect("a deployed target needs the TLS edge");
        Target {
            origin: format!("https://127.0.0.1:{port}"),
            ca: Some(tls.ca.clone()),
            token: TOKEN.into(),
            db: Some(self.db("superfield_app")),
            log: self.service_log(service, digest),
        }
    }

    /// The database of this run, as the Postgres superuser the test connects with.
    pub fn db(&self, database: &str) -> Db {
        Db {
            host: self.pg.host.into(),
            port: self.pg.port,
            user: PG_USER.into(),
            password: self.pg.password.clone(),
            database: database.into(),
        }
    }

    /// The log files of the containers `service` ran from `digest`. A container's directory is named
    /// `<service>-<12 hex digits of the digest>-<suffix>`, so a service named `platform-restored` is not
    /// `platform`. The files are in name order.
    pub fn service_log(&self, service: &str, digest: &Digest) -> Log {
        let prefix = format!("{service}-{}-", &digest.hex()[..12]);
        let mut dirs: Vec<PathBuf> = fs::read_dir(self.root.join("containers"))
            .map(|d| {
                d.flatten()
                    .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
                    .map(|e| e.path())
                    .collect()
            })
            .unwrap_or_default();
        dirs.sort();
        Log::Files(dirs.into_iter().map(|d| d.join("log")).collect())
    }

    pub fn spec(&self, release: &str, jobs: &str, services: &[String]) -> String {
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
        // A failed run prints what each container wrote, since its directory goes next.
        if std::thread::panicking() {
            if let Ok(entries) = fs::read_dir(self.root.join("containers")) {
                for e in entries.flatten() {
                    let log = fs::read_to_string(e.path().join("log")).unwrap_or_default();
                    let tail: Vec<&str> = log.lines().rev().take(40).collect();
                    eprintln!(
                        "--- container {} log tail ---",
                        e.file_name().to_string_lossy()
                    );
                    for l in tail.into_iter().rev() {
                        eprintln!("{l}");
                    }
                }
            }
        }
        // Whatever the test left running goes, so the next run starts clean. `melt deploy stop` stops what the
        // last spec names. Any process that still names this run, such as a `melt` a failed test left waiting, is
        // killed after it.
        stop_run(&self.melt, &self.dir);
        if let Err(e) = testreap::reap(&format!("{}/", self.dir.display())) {
            eprintln!("{e}");
        }
        remove_run(&self.dir);
    }
}

/// Run `melt` for one run directory, capped to the unprivileged tier, with that run's own layer cache.
pub fn melt_in(melt: &Path, dir: &Path, args: &[&str], stdin: &str) -> Out {
    let mut child = Command::new(melt)
        .args(args)
        .env(TIER_CAP, "unprivileged")
        .env("XDG_CACHE_HOME", dir.join("cache"))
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

/// Delete a run directory, read-only secrets directories included. Never panics: Drop runs while a failed test
/// unwinds, and the next run sweeps it again.
pub fn remove_run(dir: &Path) {
    testreap::remove_tree(dir);
}

/// Stop what a run's last deploy spec started.
pub fn stop_run(melt: &Path, dir: &Path) {
    let spec = dir.join("deploy.yaml");
    if spec.is_file() {
        melt_in(melt, dir, &["deploy", "stop", spec.to_str().unwrap()], "");
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Talking to the deployed edge
// ---------------------------------------------------------------------------------------------------------------

/// Where a plain exchange with the edge stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Connect,
    Write,
    Read,
}

/// A plain exchange that got no whole answer, with what the edge had done by then.
#[derive(Debug)]
pub struct EdgeError {
    pub port: u16,
    pub stage: Stage,
    pub error: std::io::Error,
    /// The bytes the edge sent before the error.
    pub received: Vec<u8>,
    /// Whether the edge's port took a fresh connection once the exchange had failed.
    pub listening: Result<(), std::io::Error>,
}

impl EdgeError {
    /// The edge closed or reset a connection it had accepted. A listener that refuses a client does this.
    pub fn closed_by_the_edge(&self) -> bool {
        use std::io::ErrorKind::*;
        self.stage != Stage::Connect
            && matches!(
                self.error.kind(),
                BrokenPipe | ConnectionReset | ConnectionAborted
            )
    }
}

impl std::fmt::Display for EdgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let listening = match &self.listening {
            Ok(()) => "its port still takes connections".to_string(),
            Err(e) => format!("its port no longer takes connections ({e})"),
        };
        write!(
            f,
            "the edge at 127.0.0.1:{} failed the exchange at {:?}: {}. It had sent {} bytes ({:?}), and {listening}",
            self.port,
            self.stage,
            self.error,
            self.received.len(),
            String::from_utf8_lossy(&self.received[..self.received.len().min(200)]),
        )
    }
}

/// One plain HTTP/1.1 exchange with the edge at `port`. The request goes out in a single write, so the edge sees
/// it whole. A connection the edge refuses, closes, or resets is an `Err` that says what the edge had done.
pub fn try_request(
    port: u16,
    method: &str,
    path: &str,
    bearer: &str,
    body: &str,
) -> Result<(u16, String), EdgeError> {
    let fail = |stage, error, received: Vec<u8>| EdgeError {
        port,
        stage,
        error,
        received,
        listening: TcpStream::connect(("127.0.0.1", port)).map(drop),
    };
    let mut s =
        TcpStream::connect(("127.0.0.1", port)).map_err(|e| fail(Stage::Connect, e, vec![]))?;
    s.set_read_timeout(Some(melt_runtime::testpg::CLIENT_TIMEOUT))
        .unwrap();
    let auth = if bearer.is_empty() {
        String::new()
    } else {
        format!("Authorization: Bearer {bearer}\r\n")
    };
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(head.as_bytes())
        .map_err(|e| fail(Stage::Write, e, vec![]))?;
    let mut raw = Vec::new();
    if let Err(e) = s.read_to_end(&mut raw) {
        return Err(fail(Stage::Read, e, raw));
    }
    let raw = String::from_utf8_lossy(&raw);
    let status = raw
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let body = raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    Ok((status, body.to_string()))
}

/// As [`try_request`], for an edge that must answer. A failed exchange panics with what the edge had done.
pub fn request(port: u16, method: &str, path: &str, bearer: &str, body: &str) -> (u16, String) {
    try_request(port, method, path, bearer, body).unwrap_or_else(|e| panic!("{e}"))
}

/// Run `git` in `dir` with the agent's bearer token. With `ca`, git trusts that authority for an https remote, and
/// verification stays on.
pub fn git(dir: &Path, ca: Option<&Path>, token: &str, args: &[&str]) -> String {
    let mut cmd = Command::new("git");
    loopback_only(&mut cmd);
    if let Some(ca) = ca {
        cmd.arg("-c")
            .arg(format!("http.sslCAInfo={}", ca.display()));
    }
    let out = cmd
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

/// One API exchange with the edge at `base`. Plain HTTP goes over a socket, and an `Err` says what the edge did
/// with it. An https edge goes through `curl`, which trusts only `ca` and never skips the check. An `Err` carries
/// what `curl` said, so a test can assert that an untrusted certificate is refused.
pub fn exchange(
    base: &str,
    ca: Option<&Path>,
    method: &str,
    path: &str,
    bearer: &str,
    body: &str,
) -> Result<(u16, String), String> {
    let Some(ca) = ca else {
        let port = base.rsplit(':').next().unwrap().parse().unwrap();
        return try_request(port, method, path, bearer, body).map_err(|e| e.to_string());
    };
    let mut cmd = Command::new("curl");
    loopback_only(&mut cmd);
    cmd.args([
        "--silent",
        "--show-error",
        "--noproxy",
        "127.0.0.1,localhost",
        "--cacert",
    ])
    .arg(ca)
    .args(["-X", method, "-H", "Content-Type: application/json"]);
    if !bearer.is_empty() {
        cmd.args(["-H", &format!("Authorization: Bearer {bearer}")]);
    }
    let out = cmd
        .args(["--data-binary", body, "-w", "\n%{http_code}"])
        .arg(format!("{base}{path}"))
        .output()
        .unwrap();
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let (reply, code) = text.rsplit_once('\n').unwrap();
    Ok((code.parse().unwrap(), reply.to_string()))
}

/// Mint an agent token, create a repository, push one commit, and clone it back. Returns the agent's token.
pub fn push_and_clone(
    base: &str,
    ca: Option<&Path>,
    work: &Path,
    repo: &str,
    text: &str,
) -> String {
    let (status, body) = exchange(
        base,
        ca,
        "POST",
        "/v1/tokens",
        TOKEN,
        r#"{"sub":"deploy","scopes":["repo:create","git:read","git:write"]}"#,
    )
    .unwrap();
    assert!((200..300).contains(&status), "mint: {status} {body}");
    let doc: serde_json::Value = serde_json::from_str(&body).unwrap();
    let agent = doc["token"].as_str().unwrap().to_string();
    let (status, body) = exchange(
        base,
        ca,
        "POST",
        "/v1/repos",
        &agent,
        &format!(r#"{{"owner":"acme","name":"{repo}"}}"#),
    )
    .unwrap();
    assert!(
        (200..300).contains(&status),
        "create {repo}: {status} {body}"
    );
    let url = format!("{base}/git/acme/{repo}.git");
    let mine = work.join(format!("{repo}-work"));
    git(
        work,
        ca,
        &agent,
        &["clone", "--quiet", &url, mine.to_str().unwrap()],
    );
    fs::write(mine.join("README.md"), text).unwrap();
    git(&mine, ca, &agent, &["add", "README.md"]);
    git(&mine, ca, &agent, &["commit", "--quiet", "-m", "first"]);
    git(
        &mine,
        ca,
        &agent,
        &["push", "--quiet", "origin", "HEAD:main"],
    );
    clone_and_read(base, ca, work, &agent, repo, &format!("{repo}-copy"), text);
    agent
}

pub fn clone_and_read(
    base: &str,
    ca: Option<&Path>,
    work: &Path,
    agent: &str,
    repo: &str,
    into: &str,
    text: &str,
) {
    let copy = work.join(into);
    let _ = fs::remove_dir_all(&copy);
    git(
        work,
        ca,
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

/// The file a host's first release reads: the bootstrap token. No database password is a file.
pub struct Secrets {
    pub token: PathBuf,
}

/// `melt init-host` on the run's Postgres: it makes the application roles and stores every role password in CCSD,
/// never in a file (feature melt-deploy-db-password-via-lease). CCSD is melt-cli's test core, whose policy lets this
/// UID's brokers read `/melt/db/app_rw` and the admin's entry, so each database workload reaches Postgres through its
/// own broker ([`Host::database`]). The harness imports the admin's password first, as the administrator does before
/// the first deploy, and init-host reaches Postgres only through the admin role's brokers, one per database it
/// touches, with nothing on standard input (feature melt-init-host-through-admin-brokers).
pub fn init_host(h: &Host) -> Secrets {
    let token = h.secret("platform-token", TOKEN);
    let secrets = h.scratch.join("init-host");
    let upstream = format!("{}:{}", h.pg.host, h.pg.port).parse().unwrap();
    let admin_path = format!("/melt/db/{PG_USER}");
    let app_path = format!("/melt/db/{APP_ROLE}");
    let ccsd = support_ccsd::TestCcsd::start(upstream, &[&app_path, &admin_path]);
    ccsd.import(&admin_path, &h.pg.password);
    let admin_brokers = ccsd.admin_brokers(
        &admin_path,
        PG_USER,
        &[PG_USER, APP_DB, "superfield_analytics", "superfield_audit"],
    );
    let mut args: Vec<String> = [
        "init-host",
        "--out",
        secrets.to_str().unwrap(),
        "--ccsd-socket",
        ccsd.socket.to_str().unwrap(),
        "--owner-uid",
        &support_ccsd::me().to_string(),
        "--generate",
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();
    args.extend(admin_brokers.args());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let init = h.melt(&args, "");
    drop(admin_brokers);
    assert_eq!(init.code, 0, "{}", init.text);
    assert!(init.text.contains(&app_path), "{}", init.text);
    assert!(
        !secrets.join("db").exists(),
        "init-host wrote a password file"
    );
    let phrase = init.text.lines().last().unwrap().trim().to_string();
    let app_password = role_password(&phrase, APP_ROLE);
    // The recomputed password is the real one: it logs in, directly, as the role. So a scan for it is a scan for
    // the password the broker holds.
    melt_pg::Connection::connect(&ConnectOptions {
        user: APP_ROLE.into(),
        password: Redacted::new(app_password.clone()),
        ..h.db_options(APP_DB)
    })
    .unwrap_or_else(|e| panic!("{APP_ROLE} with the derived password: {e}"));
    let brokers = Brokers::new(ccsd, vec![h.pg.password.clone(), app_password], secrets);
    assert!(h.ccsd.set(brokers).is_ok(), "init_host ran twice");
    Secrets { token }
}

/// `melt init-host`'s password for `role` at epoch 1, recomputed from the phrase it printed: HKDF-SHA256 with salt
/// `melt-init-host-v1` and info `epoch:1:db-role:<role>`, base64url (melt-cli's `tests/deploy_db_broker.rs` does the
/// same with the `hkdf` crate; this uses `ring`, which Platform already links).
pub fn role_password(phrase: &str, role: &str) -> String {
    use base64::Engine as _;
    let entropy = melt_auth::mnemonic::parse(phrase).unwrap();
    let prk =
        ring::hkdf::Salt::new(ring::hkdf::HKDF_SHA256, b"melt-init-host-v1").extract(&entropy[..]);
    let info = format!("epoch:1:db-role:{role}");
    let info = [info.as_bytes()];
    let okm = prk.expand(&info, ring::hkdf::HKDF_SHA256).unwrap();
    let mut out = [0u8; 32];
    okm.fill(&mut out).unwrap();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(out)
}

/// Every bound broker session of a run, `(session, incarnation, last bound or renewed)`, which the renewer keeps
/// alive.
type Sessions = Arc<Mutex<Vec<([u8; 16], [u8; 16], std::time::Instant)>>>;

/// One broker endpoint: its directory, and the CCSD session it serves under.
struct Endpoint {
    dir: support_ccsd::Dir,
    session: [u8; 16],
    incarnation: [u8; 16],
}

/// CCSD core, every role password it holds, and one broker per database workload of the run.
///
/// The harness stands in for what CCSD does not do yet (melt's `docs/design/deploy.md`, "What the operator still
/// does by hand"): it binds a session for each workload, starts its broker, and renews each session before its
/// 60-second window ends, as CCSD's lifecycle watcher would. One UID is administrator, broker and workload, the
/// development host's limit.
pub struct Brokers {
    ccsd: support_ccsd::TestCcsd,
    /// The admin's password and the application role's, for the no-secret scan.
    pub passwords: Vec<String>,
    /// What `melt init-host` wrote: the key file, and never a password.
    pub init_out: PathBuf,
    endpoints: Mutex<BTreeMap<String, Endpoint>>,
    sessions: Sessions,
    stop: Arc<AtomicBool>,
    renewer: Option<std::thread::JoinHandle<()>>,
    /// The runtime every broker and its relays run on.
    relays: tokio::runtime::Runtime,
}

impl Brokers {
    fn new(ccsd: support_ccsd::TestCcsd, passwords: Vec<String>, init_out: PathBuf) -> Brokers {
        let sessions: Sessions = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let renewer = {
            let (rt, sessions, stop) = (
                Arc::clone(&ccsd.rt),
                Arc::clone(&sessions),
                Arc::clone(&stop),
            );
            std::thread::spawn(move || {
                // Core refuses a renewal sooner than 20 s after the last one, and the window is 60 s. Each session is
                // renewed 22 s after its last bind or renewal, and tried again every second until core takes it.
                let due = std::time::Duration::from_secs(22);
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    for (session, incarnation, last) in sessions.lock().unwrap().iter_mut() {
                        if last.elapsed() < due {
                            continue;
                        }
                        let seen = ccsd_core::runtime::Presence {
                            incarnation_id: *incarnation,
                            service_id: [1; 16],
                            digest: [8; 32],
                            observed_at: support_ccsd::now(),
                        };
                        match rt.renew_session(support_ccsd::me(), *session, seen) {
                            Ok(_) => *last = std::time::Instant::now(),
                            Err(e) => eprintln!("renewing a broker session failed: {e:?}"),
                        }
                    }
                }
            })
        };
        Brokers {
            ccsd,
            passwords,
            init_out,
            endpoints: Mutex::default(),
            sessions,
            stop,
            renewer: Some(renewer),
            relays: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .enable_all()
                .build()
                .unwrap(),
        }
    }

    /// The endpoint directory of workload `name`, serving `role` on `database`. The first call binds its session and
    /// starts its broker. Each workload has its own: `melt deploy` refuses two workloads on one endpoint.
    pub fn endpoint(&self, name: &str, role: &str, database: &str) -> PathBuf {
        let mut endpoints = self.endpoints.lock().unwrap();
        if let Some(e) = endpoints.get(name) {
            return e.dir.0.clone();
        }
        let path = format!("/melt/db/{role}");
        let mut incarnation = [0u8; 16];
        getrandom::fill(&mut incarnation).unwrap();
        let session = self.ccsd.session(&path, incarnation);
        let dir = support_ccsd::Dir::new(&name.chars().take(8).collect::<String>());
        // The broker runs on this harness's own runtime, not on the one CCSD core's daemon answers on: core makes
        // every grant and reauthorization durable before it answers, and while it waits on the disk the relays of
        // Platform's open connections must keep moving. Otherwise as `support_ccsd::TestCcsd::broker`.
        let authority = Arc::new(ccsd_core::pg_broker::WireCore {
            socket: self.ccsd.socket.clone(),
            session_id: session,
            incarnation_id: incarnation,
            timeout: std::time::Duration::from_secs(10),
        });
        let _g = self.relays.enter();
        let broker = ccsd_core::pg_broker::PgBroker::bind(
            ccsd_core::pg_broker::PgBrokerConfig {
                socket_dir: dir.0.clone(),
                socket_number: BROKER_SOCKET,
                upstream: self.ccsd.upstream,
                upstream_tls: None,
                path: path.clone(),
                database: database.into(),
                role: role.into(),
                scopes: std::collections::BTreeSet::from([support_ccsd::SCOPE.to_string()]),
                handshake_timeout: std::time::Duration::from_secs(30),
                login_from_secret: false,
            },
            authority,
        )
        .unwrap();
        self.relays.spawn(broker.run());
        self.sessions
            .lock()
            .unwrap()
            .push((session, incarnation, std::time::Instant::now()));
        let out = dir.0.clone();
        endpoints.insert(
            name.to_string(),
            Endpoint {
                dir,
                session,
                incarnation,
            },
        );
        out
    }

    /// Every file under `dirs`, CCSD's store, what init-host wrote, and every broker endpoint that holds one of the
    /// role passwords.
    pub fn files_with_a_password(&self, dirs: &[&Path]) -> Vec<PathBuf> {
        let endpoints = self.endpoints.lock().unwrap();
        let mut all: Vec<&Path> = dirs.to_vec();
        all.push(&self.ccsd.store.0);
        all.push(&self.init_out);
        all.extend(endpoints.values().map(|e| e.dir.0.as_path()));
        let mut out = Vec::new();
        for pw in &self.passwords {
            for d in &all {
                out.extend(support_ccsd::files_holding(d, pw.as_bytes()));
            }
        }
        out
    }

    /// The role passwords `bytes` holds, by index into `passwords`.
    pub fn leaks(&self, bytes: &[u8]) -> Vec<usize> {
        self.passwords
            .iter()
            .enumerate()
            .filter(|(_, pw)| bytes.windows(pw.len()).any(|w| w == pw.as_bytes()))
            .map(|(i, _)| i)
            .collect()
    }
}

impl Drop for Brokers {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.renewer.take() {
            let _ = t.join();
        }
    }
}
