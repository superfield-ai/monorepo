//! The native reference app, deployed and run end to end through the shipped `fastenv serve`
//! (feature `melt-native-reference-app-grant-host-e2e`; `melt/docs/design/deploy.md`, "The reference app on the
//! native provider").
//!
//! The app is `melt/examples/native-reference`: an `api` (HTTP, and the Melt queue API over mutual-TLS QUIC, with
//! Postgres reached through CCSD brokers) and a `worker` the scheduler starts. Its spec is the checked-in
//! `melt/examples/native-reference/deploy.yaml`, written out with this run's root and ports.
//!
//! Three cases run everywhere (the CI tier): `the_reference_images_build_reproducibly`,
//! `the_reference_spec_plans_on_the_fixture_provider` and
//! `a_quic_failure_is_the_missing_ingress_only_when_nothing_listens_and_the_connect_times_out`. The three
//! `grant_host_*` cases need a grant host: the installed `fastenv-ns` with its AppArmor userns grant and a delegated
//! cgroup v2 subtree. With `FASTENV_HOST_GRANT=1` a missing prerequisite fails the test. Without it each prints
//! `not run:` and passes, which is no evidence, and all three are in `ci/not-run-in-ci.tsv`. The evidence is advisory
//! developer-host evidence, never protected-runner proof.
//!
//! REAL in a grant-host run: `melt image build --points-from`, `melt registry serve`, the shipped `fastenv serve`,
//! `fastenv watchdog`, `fastenv record-profile`, `fastenv register-volume` and `fastenv run-enrolled --renew` with the
//! installed `fastenv-ns`, the shipped `ccsd`, `ccsd-ctl` and `ccsd-pg-broker`, `melt deploy`, `melt deploy
//! scheduler` and `melt deploy stop`, the upstream Postgres image Melt's own tests pin, and a QUIC call from this
//! process to the api's queue API through a `datagram_ingress` endpoint. The CCSD policy and the vault are real.
//! `initdb` gets only CCSD's SCRAM verifier of the admin password. The `lock-down` step requires that Postgres refuses
//! a login without the password, and the `cleanup` step that no spec, record or log of the run holds the password or a
//! verifier.
//!
//! Each step prints `step <name>: ok` or `step <name>: refused: <the first refusal>`, in the order build, registry,
//! serve, volumes, ccsd, database, lock-down, deploy, http, quic-task, scheduler-renewal, stop, cleanup, and the log of
//! the run holds them.
//!
//! A refused step, or a panic, keeps the run's evidence under `~/tmp/melt-reference-evidence/<run>` before the run
//! directory goes, and prints that path: the server logs, the specs, the deployment record, the `fastenv
//! record-profile` output and report, the server's journal and every job's captured output. With
//! `MELT_REFERENCE_DEFEAT_FAIL_MIGRATE=1` the full case forces the `migrate` job to exit 1, checks the kept evidence,
//! and fails: a defeat run is never a pass. `MELT_REFERENCE_DEFEAT_TRUST_AUTH=1` makes `initdb` trust every login, and
//! the full case must then stop at `lock-down` and fail. `MELT_REFERENCE_DEFEAT_QUIC_OTHER_FAILURE=1` keeps the QUIC
//! ingress in the QUIC defeat case and makes its client expect another server name, and that case must then fail.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fastenv::wire_serve::{operator_socket, placement_for, OperatorConfig};
use rcgen::{
    BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use serde_json::{json, Value};

const DEPLOY: &str = "melt-deploy";
const SCHEDULER: &str = "melt-scheduler";
const DEPLOYMENT: &str = "reference";
/// The principal `ccsd --fastenv` watches the server as, and the receipt issuer the server enrolls for it.
const WATCHER: &str = "ccsd-watcher";
const ISSUER_ID: &str = "07070707070707070707070707070707";
const AUDIENCE: &str = "fastenv-reference";
const DOMAIN: &str = "reference";
const REPO_API: &str = "registry.example/reference/api";
const REPO_WORKER: &str = "registry.example/reference/worker";
const SPEC: &str = include_str!("../../../examples/native-reference/deploy.yaml");
/// The in-job port of the worker's `queue-api` egress endpoint, as the spec's `MELT_WORKER_API_ADDR` names it.
const WORKER_EGRESS_PORT: u16 = 7444;
const PG_ADMIN_PATH: &str = "/melt/db/postgres";
const PG_PROVIDER: &str = "melt-pg";
/// The digest the administrator states for its own broker session.
const ADMIN_DIGEST: [u8; 32] = [7; 32];
const SCOPE: &str = "connect";
/// The lifetime of the scheduler's token. Short, so a run outlives it.
const SCHEDULER_TOKEN_SECS: u64 = 60;
/// The group role the forced job exit of the defeat run grants to. No cluster has it, so `api migrate` exits 1 and
/// names it in its output.
const FORCED_EXIT_GROUP: &str = "forced_job_exit_no_such_group";
/// The server name of the api's certificate.
const QUIC_NAME: &str = "api.internal";
/// How a `quic-task` refusal starts when the queue API has no QUIC ingress: [`quic_refusal`].
const NO_QUIC_INGRESS: &str = "no QUIC ingress: nothing listens on UDP";
/// The installed launcher this evidence names, as its sha256 prefix.
const LAUNCHER: &str = "/usr/local/libexec/fastenv/fastenv-ns";

// ---- the host ---------------------------------------------------------------------------------------------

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

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

/// Cache trees are sealed read-only: make them removable before the directory goes.
fn unseal(p: &Path) {
    if let Ok(m) = fs::symlink_metadata(p) {
        if m.is_dir() {
            let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o700));
            for e in fs::read_dir(p).into_iter().flatten().flatten() {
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
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).unwrap();
        Dir(d)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        unseal(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Kill every process under a cgroup and remove it.
fn drop_cgroup(dir: &Path) {
    let _ = fs::write(dir.join("cgroup.kill"), "1");
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.path().is_dir() {
            drop_cgroup(&e.path());
        }
    }
    let until = Instant::now() + Duration::from_secs(15);
    while fs::remove_dir(dir).is_err() && dir.exists() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A child process with its output in a log file. Killed and reaped on drop.
struct Proc {
    _name: String,
    child: Child,
    log: PathBuf,
}

impl Proc {
    fn spawn(name: &str, mut cmd: Command, log: &Path) -> Proc {
        let out = fs::File::create(log).unwrap();
        let child = cmd
            // A group of its own, so a kill also ends what `run-enrolled` started.
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .spawn()
            .unwrap_or_else(|e| panic!("cannot start {name}: {e}"));
        Proc {
            _name: name.into(),
            child,
            log: log.into(),
        }
    }

    fn text(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// SIGTERM, then wait for the exit. `None` when it did not exit in `secs`.
    fn terminate(&mut self, secs: u64) -> Option<std::process::ExitStatus> {
        // SAFETY: kill on the pid of our own child.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let until = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < until {
            if let Ok(Some(s)) = self.child.try_wait() {
                return Some(s);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    /// SIGKILL to the child's whole process group, while the child still holds the group's id.
    fn kill(&mut self) {
        if self.alive() {
            // SAFETY: the group of our own child, which is not reaped.
            unsafe { libc::kill(-(self.child.id() as i32), libc::SIGKILL) };
        }
        let _ = self.child.wait();
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            self.kill();
        }
    }
}

// ---- the evidence of a failure ------------------------------------------------------------------------------

/// Hard link every capture file under `from` to the same relative path under `to`. A workload's output goes with its
/// incarnation: a failed deploy's rollback removes a service the release added, `melt deploy stop` removes every
/// workload, and fastenv then removes the capture. A link made while the incarnation exists keeps the bytes.
fn link_captures(from: &Path, to: &Path) {
    for e in fs::read_dir(from).into_iter().flatten().flatten() {
        let (src, dst) = (e.path(), to.join(e.file_name()));
        let Ok(t) = e.file_type() else { continue };
        if t.is_dir() {
            link_captures(&src, &dst);
        } else if t.is_file()
            && src.extension().is_some_and(|x| x == "log")
            && !dst.exists()
            && fs::create_dir_all(to).is_ok()
        {
            // The file can go between the listing and the link.
            let _ = fs::hard_link(&src, &dst);
        }
    }
}

/// A thread that calls `tick` every `every` until it is dropped.
struct Ticker {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Ticker {
    fn start(every: Duration, mut tick: impl FnMut() + Send + 'static) -> Ticker {
        let stop = Arc::new(AtomicBool::new(false));
        let seen = stop.clone();
        let thread = std::thread::spawn(move || {
            while !seen.load(Ordering::SeqCst) {
                tick();
                std::thread::sleep(every);
            }
        });
        Ticker {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Ticker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Copy the regular files under `from` into `to`, except the directories of delivered spec files (`*.files`).
/// A file that cannot be read is skipped: keeping evidence never hides the failure it is kept for.
fn copy_tree(from: &Path, to: &Path) {
    for e in fs::read_dir(from).into_iter().flatten().flatten() {
        let (src, dst) = (e.path(), to.join(e.file_name()));
        let Ok(t) = e.file_type() else { continue };
        if t.is_dir() && !src.extension().is_some_and(|x| x == "files") {
            copy_tree(&src, &dst);
        } else if t.is_file() && fs::create_dir_all(to).is_ok() {
            let _ = fs::copy(&src, &dst);
        }
    }
}

/// Copy what says why a run failed from its directory `root` into `to`. Keys, tokens, the CCSD store and the volumes
/// stay behind.
fn copy_evidence(root: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir_all(to)?;
    fs::set_permissions(to, fs::Permissions::from_mode(0o700))?;
    for e in fs::read_dir(root)?.flatten() {
        let src = e.path();
        // The server logs, the specs and the operator's config, which holds no secret.
        let kept = src
            .extension()
            .is_some_and(|x| x == "log" || x == "yaml" || x == "pid")
            || e.file_name() == "op.json";
        if kept && e.file_type().is_ok_and(|t| t.is_file()) {
            let _ = fs::copy(&src, to.join(e.file_name()));
        }
    }
    // The record-profile report, the deploy's records and rotation broker logs, the job outputs and the server's
    // journal. `melt/images` is melt's image store: large, and the same bytes on every run.
    for dir in [
        "evidence",
        "melt/native",
        "melt/pg-rotation",
        "job-output",
        "op/state/journal",
    ] {
        copy_tree(&root.join(dir), &to.join(dir));
    }
    let mut load = String::new();
    for f in [
        "/proc/loadavg",
        "/proc/pressure/cpu",
        "/proc/pressure/io",
        "/proc/pressure/memory",
    ] {
        load.push_str(&format!(
            "{f}\n{}",
            fs::read_to_string(f).unwrap_or_default()
        ));
    }
    fs::write(to.join("load.txt"), load)
}

/// The cargo target dir of this test: the melt binary is at `<target>/<profile>/melt`.
fn target_dir() -> PathBuf {
    Path::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .ancestors()
        .nth(2)
        .unwrap()
        .to_path_buf()
}

/// `cargo <args>` into this test's own target directory, with `rustflags` as `RUSTFLAGS`, or with none.
fn cargo(args: &[&str], rustflags: Option<&str>) {
    let mut c = Command::new(env!("CARGO"));
    c.args(args)
        .arg("--target-dir")
        .arg(target_dir())
        .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        // The encoded form would win over `RUSTFLAGS`.
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS");
    if let Some(f) = rustflags {
        c.env("RUSTFLAGS", f);
    }
    let status = c.status().unwrap();
    assert!(status.success(), "cargo {args:?} failed");
}

/// A workspace binary built into this test's own target directory, and its path.
fn workspace_bin(package: &str, bin: &str) -> PathBuf {
    cargo(
        &["build", "--quiet", "--locked", "-p", package, "--bin", bin],
        None,
    );
    let p = target_dir().join("debug").join(bin);
    assert!(p.is_file(), "no {}", p.display());
    p
}

/// The reference app's two binaries, built static so the image needs no libc:
/// `cargo build -p native-reference --release --target <host triple>` with RUSTFLAGS
/// `-C target-feature=+crt-static`. `--target` keeps the flag off build scripts and procedural macros.
fn static_bins() -> (PathBuf, PathBuf) {
    let triple = format!("{}-unknown-linux-gnu", std::env::consts::ARCH);
    cargo(
        &[
            "build",
            "--quiet",
            "--locked",
            "-p",
            "native-reference",
            "--release",
            "--target",
            &triple,
        ],
        Some("-C target-feature=+crt-static"),
    );
    let dir = target_dir().join(&triple).join("release");
    (dir.join("api"), dir.join("worker"))
}

// ---- the images -------------------------------------------------------------------------------------------

/// A spec with this run's names in place of the checked-in placeholders.
struct Names {
    root: PathBuf,
    /// `host:port` of the node registry.
    registry: String,
    /// The host loopback ports of the relay's ingress endpoints.
    quic: u16,
    pg: u16,
    api: u16,
    /// `(layout, digest)` of each built image.
    api_image: Option<(PathBuf, String)>,
    worker_image: Option<(PathBuf, String)>,
}

impl Names {
    /// The checked-in spec, parsed, with each placeholder replaced.
    fn spec(&self) -> Value {
        let text = SPEC
            .replace("/native-reference-root", &self.root.display().to_string())
            .replace(
                "address: \"127.0.0.1:7443\"",
                &format!("address: \"127.0.0.1:{}\"", self.quic),
            )
            .replace(
                "registry: 'http://127.0.0.1:5000'",
                &format!("registry: 'http://{}'", self.registry),
            );
        let mut v: Value = serde_saphyr::from_str(&text).expect("the checked-in spec parses");
        let upstream = json!(format!("127.0.0.1:{}", self.pg));
        v["pg_rotation"][0]["upstream"] = upstream.clone();
        let initdb = &mut v["jobs"][0];
        assert_eq!(initdb["name"], "initdb", "the first job of the spec");
        initdb["scram_verifier"]["destination"] = upstream;
        for section in ["jobs", "services"] {
            for w in v[section].as_array_mut().into_iter().flatten() {
                let image = w["image"].as_str().unwrap_or_default().to_owned();
                let built = if image.starts_with(REPO_API) {
                    self.api_image.as_ref().map(|i| (REPO_API, i))
                } else if image.starts_with(REPO_WORKER) {
                    self.worker_image.as_ref().map(|i| (REPO_WORKER, i))
                } else {
                    None
                };
                if let Some((repo, (layout, digest))) = built {
                    w["image"] = Value::String(format!("{repo}:1@{digest}"));
                    w["layout"] = Value::String(layout.display().to_string());
                }
            }
        }
        v
    }

    /// The spec of the first phase: Postgres alone. `melt deploy` provisions a `pg_rotation` entry before it touches
    /// any workload, so the database runs before the entry is declared ("Operator order for a new host").
    fn database_spec(&self) -> Value {
        let mut v = self.spec();
        v["release"] = "native-reference-db".into();
        let keep = |section: &str, name: &str, v: &mut Value| {
            let all = v[section].as_array().cloned().unwrap_or_default();
            v[section] = Value::Array(all.into_iter().filter(|w| w["name"] == name).collect());
        };
        keep("jobs", "initdb", &mut v);
        keep("services", "postgres", &mut v);
        let o = v.as_object_mut().unwrap();
        o.remove("queue_api");
        o.remove("pg_rotation");
        v
    }
}

fn write_spec(path: &Path, v: &Value) {
    // JSON is YAML.
    fs::write(path, serde_json::to_string_pretty(v).unwrap()).unwrap();
}

/// `melt image build` of `binary` into `out` with the image points of the spec file `spec` for `repository`.
/// Returns the manifest digest it prints.
fn build_image(binary: &Path, out: &Path, spec: &Path, repository: &str) -> Result<String, String> {
    let o = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .args(["image", "build", "--binary"])
        .arg(binary)
        .arg("--out")
        .arg(out)
        .arg("--points-from")
        .arg(spec)
        .args(["--repository", repository])
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    if !o.status.success() {
        return Err(format!("melt image build exited {:?}: {text}", o.status));
    }
    text.lines()
        .find_map(|l| l.strip_prefix("digest: "))
        .map(str::to_owned)
        .ok_or_else(|| format!("no digest line: {text}"))
}

// ---- the PKI ----------------------------------------------------------------------------------------------

/// A throwaway authority and the queue API's two identities: the server's (`api`) and the deploy controller's
/// (`ctl`), as files `<name>.pem` and `<name>.key` in `dir`, with `ca.pem` and `ca.key`.
fn write_pki(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    let ca_key = KeyPair::generate().unwrap();
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    ca.distinguished_name
        .push(rcgen::DnType::CommonName, "native-reference-ca");
    fs::write(dir.join("ca.pem"), ca.self_signed(&ca_key).unwrap().pem()).unwrap();
    fs::write(dir.join("ca.key"), ca_key.serialize_pem()).unwrap();
    let issuer = Issuer::new(ca, ca_key);
    for name in ["api", "ctl"] {
        let key = KeyPair::generate().unwrap();
        let mut p = CertificateParams::new(vec![
            "api.internal".to_string(),
            "localhost".to_string(),
            "127.0.0.1".to_string(),
        ])
        .unwrap();
        p.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        p.distinguished_name.push(
            rcgen::DnType::CommonName,
            format!("native-reference-{name}"),
        );
        let cert = p.signed_by(&key, &issuer).unwrap();
        fs::write(dir.join(format!("{name}.pem")), cert.pem()).unwrap();
        fs::write(dir.join(format!("{name}.key")), key.serialize_pem()).unwrap();
        fs::set_permissions(
            dir.join(format!("{name}.key")),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    fs::set_permissions(dir.join("ca.key"), fs::Permissions::from_mode(0o600)).unwrap();
}

/// The files a spec's `secrets` and `queue_api` name, under `root`: the PKI and the session key.
fn write_inputs(root: &Path) {
    write_pki(&root.join("pki"));
    fs::create_dir_all(root.join("secrets")).unwrap();
    let mut key = [0u8; 24];
    getrandom::fill(&mut key).unwrap();
    let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
    fs::write(root.join("secrets/session_key"), hex).unwrap();
}

fn free_port() -> u16 {
    let l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    l.local_addr().unwrap().port()
}

fn sha256_prefix(path: &str) -> String {
    let o = Command::new("sha256sum").arg(path).output().unwrap();
    String::from_utf8_lossy(&o.stdout)
        .chars()
        .take(16)
        .collect::<String>()
}

// ---- the CI-tier cases --------------------------------------------------------------------------------------

#[test]
fn the_reference_images_build_reproducibly() {
    let dir = Dir::new("nrb");
    let root = dir.0.clone();
    // The checked-in spec itself: `melt image build --points-from` needs only a spec that parses.
    let spec = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../../examples/native-reference/deploy.yaml");
    let (api, worker) = static_bins();
    for (bin, repo) in [(&api, REPO_API), (&worker, REPO_WORKER)] {
        let first = build_image(bin, &root.join("one"), &spec, repo).unwrap();
        // A second build a moment later, into another directory, names the same digest.
        std::thread::sleep(Duration::from_millis(1100));
        let second = build_image(bin, &root.join("two"), &spec, repo).unwrap();
        assert_eq!(first, second, "{repo} did not build reproducibly");
        assert!(first.starts_with("sha256:"), "{first}");
        fs::remove_dir_all(root.join("one")).unwrap();
        fs::remove_dir_all(root.join("two")).unwrap();
    }
}

#[test]
fn the_reference_spec_plans_on_the_fixture_provider() {
    use melt_runtime::native_job_fixture::{serve, FixtureProvider};
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;

    let dir = Dir::new("nrp");
    let root = dir.0.clone();
    fs::create_dir_all(root.join("melt")).unwrap();
    // `initdb` and `postgres` name `user: postgres`, which the plan resolves from the pinned image's own passwd
    // file. The image is read from the image store under the spec's runtime root, so a plan on a host with no
    // network never pulls it.
    let store = melt_runtime::testpg::ensure_image()
        .unwrap_or_else(|e| panic!("the pinned Postgres image is not in the melt store: {e}"));
    std::os::unix::fs::symlink(store, root.join("melt/images")).unwrap();
    write_inputs(&root);
    // The volumes the operator registers, as the fixture provider serves them: `<root>/vols/<id>`.
    let data = root.join("volumes/data");
    for v in ["pgdata", "pg-app", "pg-admin", "lease"] {
        fs::create_dir_all(data.join(v)).unwrap();
        fs::set_permissions(data.join(v), fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir_all(root.join("vols")).unwrap();
        std::os::unix::fs::symlink(data.join(v), root.join("vols").join(v)).unwrap();
    }
    // The two brokers' sockets, which `melt deploy plan` checks for a listener.
    let _app = UnixListener::bind(data.join("pg-app/.s.PGSQL.6571")).unwrap();
    let _admin = UnixListener::bind(data.join("pg-admin/.s.PGSQL.6572")).unwrap();
    // CCSD's socket, which `melt deploy plan` requires for the `scram_verifier` of `initdb`.
    let _ccsd = UnixListener::bind(root.join("ccsd.sock")).unwrap();
    fs::write(root.join("token"), "token\n").unwrap();
    let (api, worker) = static_bins();
    let layouts = root.join("layouts");
    let mut names = Names {
        root: root.clone(),
        registry: "127.0.0.1:5000".into(),
        quic: 7443,
        pg: 6570,
        api: 8080,
        api_image: None,
        worker_image: None,
    };
    let first = root.join("first.yaml");
    write_spec(&first, &names.spec());
    names.api_image = Some((
        layouts.join("api"),
        build_image(&api, &layouts.join("api"), &first, REPO_API).unwrap(),
    ));
    names.worker_image = Some((
        layouts.join("worker"),
        build_image(&worker, &layouts.join("worker"), &first, REPO_WORKER).unwrap(),
    ));
    let spec = root.join("deploy.yaml");
    write_spec(&spec, &names.spec());

    let provider = FixtureProvider::new();
    provider.set_profiles(&["native-service", "native-worker"]);
    // The mode of a `scram_verifier` job, which the provider holds until CCSD releases it.
    provider.set_credential_modes(&["none", "ccsd-proxy"]);
    provider.set_relay(
        &["pg", "api", "queue-in"],
        &[
            ("pg-health", 6543, &["/"]),
            ("api-health", 8080, &["/healthz"]),
        ],
    );
    provider.set_egress(&["queue-api"]);
    provider.set_volume_root(&root.join("vols"));
    serve(&root.join("v1.sock"), Arc::new(provider.clone())).unwrap();

    let before = fs::read_dir(root.join("melt")).unwrap().count();
    let o = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .args(["deploy", "plan"])
        .arg(&spec)
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(o.status.code(), Some(0), "{text}");
    // Every mapping the reference app declares is named.
    for want in [
        "initdb:",
        "migrate:",
        "postgres:",
        "api: database postgres as role app_rw through its CCSD broker: volume pg-app mounted read-only at /run/melt-db/pg-app, socket 6571, no password",
        "migrate: database postgres as role app_admin through its CCSD broker: volume pg-admin mounted read-only at /run/melt-db/pg-admin, socket 6572, no password",
        "api: ingress through the relay endpoints api, queue-in",
        "worker: egress through the relay endpoints queue-api",
        "worker: lease volume lease mounted read-only at /run/melt-lease, one socket for each replica",
        "postgres: image registry-1.docker.io/library/postgres:16@sha256:ca0bd484cb98bf4b24eb1010e73fb3fcbd6714d240fbc1a10eea5b7dbecb641d is imported into the node registry at deploy",
        "initdb: image registry-1.docker.io/library/postgres:16@sha256:ca0bd484cb98bf4b24eb1010e73fb3fcbd6714d240fbc1a10eea5b7dbecb641d is imported into the node registry at deploy",
    ] {
        assert!(text.contains(want), "the plan does not name {want:?}:\n{text}");
    }
    // A plan changes nothing: no effect reached the provider, and the runtime root is as it was.
    assert!(provider.effects().is_empty(), "{:?}", provider.effects());
    assert_eq!(fs::read_dir(root.join("melt")).unwrap().count(), before);
}

// ---- the grant-host run -------------------------------------------------------------------------------------

/// What a run does differently from the full one. The defeat runs each change one thing.
#[derive(Clone, Copy)]
struct Opts {
    /// The spec's api does not name the QUIC ingress and the relay table does not declare it.
    drop_quic_ingress: bool,
    /// The renewal of the scheduler's token stays on for the whole run. False turns it off ([`stop_renewal`]) once
    /// the quic-task step is done.
    renew: bool,
    /// The `migrate` job grants to a role that does not exist, so it exits 1.
    fail_migrate: bool,
    /// `initdb` trusts every login in place of requiring SCRAM.
    trust_auth: bool,
    /// The server name this process expects of the queue API. Any other than [`QUIC_NAME`] is a connection failure
    /// that has nothing to do with the ingress.
    quic_name: &'static str,
}

impl Opts {
    /// The full run, of which each defeat run changes one thing.
    const FULL: Opts = Opts {
        drop_quic_ingress: false,
        renew: true,
        fail_migrate: false,
        trust_auth: false,
        quic_name: QUIC_NAME,
    };
}

/// The first refusal of a run: the step it stopped at and why.
#[derive(Debug)]
struct Stopped {
    step: &'static str,
    why: String,
}

type Step = Result<(), String>;

/// One run: the log, and every process the run started, dropped in the order that stops the clients first.
struct Run {
    log: Vec<String>,
    log_file: PathBuf,
    _root: Dir,
    /// Where the evidence of a failure was kept, once it was.
    kept: Option<PathBuf>,
    captures: Option<Ticker>,
    opts: Opts,
    names: Names,
    // Dropped in order: the scheduler, the brokers and ccsd, then the servers, then the directories.
    scheduler: Option<Proc>,
    admin_broker: Option<Proc>,
    ccsd: Option<Proc>,
    /// The seal service that holds ccsd's KEK (feature `ccsd-software-seal-retired`), dropped after ccsd.
    seal: Option<Proc>,
    serve: Vec<Proc>,
    cfg: Option<Value>,
    registry: Option<Proc>,
    fastenv: PathBuf,
    scheduler_started: Option<Instant>,
    admin_pw: String,
}

impl Drop for Run {
    fn drop(&mut self) {
        // The brokers `melt deploy` started stop with the deploy's own stop, or here.
        for f in ["pg-rotation"] {
            let dir = self.names.root.join("melt").join(f);
            for e in fs::read_dir(dir).into_iter().flatten().flatten() {
                if e.path().extension().is_some_and(|x| x == "pid") {
                    if let Ok(pid) = fs::read_to_string(e.path()) {
                        if let Ok(pid) = pid.trim().parse::<i32>() {
                            // SAFETY: a pid this run's own deploy wrote.
                            unsafe { libc::kill(pid, libc::SIGKILL) };
                        }
                    }
                }
            }
        }
        self.scheduler.take();
        self.admin_broker.take();
        self.ccsd.take();
        self.seal.take();
        for c in &mut self.serve {
            c.kill();
        }
        if let Some(cfg) = &self.cfg {
            if let Ok(c) = OperatorConfig::parse(&cfg.to_string()) {
                if let Ok(p) = placement_for(&c) {
                    drop_cgroup(&p.root);
                }
            }
        }
        self.registry.take();
        // A panic skips the step's own refusal line, so the evidence is kept here, after every process ended.
        if std::thread::panicking() && self.kept.is_none() {
            self.keep_evidence();
        }
        // The capture ticker makes `<root>/job-output` as it links a file. Fields drop after this, `_root` first,
        // so a ticker left running would make the folder again once the root was removed, empty, under `~/tmp`.
        self.captures.take();
    }
}

impl Run {
    fn say(&mut self, line: String) {
        println!("{line}");
        self.log.push(line.clone());
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log_file)
            .unwrap();
        let _ = writeln!(f, "{line}");
    }

    /// Keep the run's evidence under `~/tmp/melt-reference-evidence`, and print where.
    fn keep_evidence(&mut self) {
        let root = self.root();
        link_captures(&root.join("op/state/logs"), &root.join("job-output"));
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let to = PathBuf::from(std::env::var_os("HOME").expect("HOME"))
            .join("tmp/melt-reference-evidence")
            .join(format!(
                "{}-{at}",
                root.file_name().unwrap_or_default().to_string_lossy()
            ));
        self.say(format!("evidence: kept under {}", to.display()));
        match copy_evidence(&root, &to) {
            Ok(()) => self.kept = Some(to),
            Err(e) => self.say(format!("evidence: not kept under {}: {e}", to.display())),
        }
    }

    fn step(
        &mut self,
        name: &'static str,
        f: impl FnOnce(&mut Run) -> Step,
    ) -> Result<(), Stopped> {
        match f(self) {
            Ok(()) => {
                self.say(format!("step {name}: ok"));
                Ok(())
            }
            Err(why) => {
                self.say(format!("step {name}: refused: {why}"));
                self.keep_evidence();
                Err(Stopped { step: name, why })
            }
        }
    }

    fn root(&self) -> PathBuf {
        self.names.root.clone()
    }

    fn op_json(&self) -> PathBuf {
        self.root().join("op.json")
    }

    /// `fastenv run-enrolled` as `principal` around `cmd`, with its output in `log`.
    fn enrolled(
        &self,
        principal: &str,
        token: &str,
        renew: bool,
        ttl: Option<u64>,
        cmd: &[&str],
        log: &Path,
    ) -> Proc {
        let mut c = Command::new(&self.fastenv);
        c.arg("run-enrolled")
            .arg("--wire-config")
            .arg(self.op_json())
            .args(["--principal", principal, "--out"])
            .arg(self.root().join(token));
        if renew {
            c.arg("--renew");
        }
        if let Some(t) = ttl {
            c.args(["--ttl-secs", &t.to_string()]);
        }
        c.arg("--").args(cmd).current_dir(self.root());
        Proc::spawn(principal, c, log)
    }

    /// `melt <args>` enrolled as the deploy principal, to its end. The output, whatever the exit.
    fn melt_deploy(&self, args: &[&str], tag: &str) -> (Option<i32>, String) {
        let log = self.root().join(format!("{tag}.log"));
        let melt = &*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak();
        let mut cmd = vec![melt];
        cmd.extend_from_slice(args);
        let mut p = self.enrolled(DEPLOY, "token", true, None, &cmd, &log);
        let until = Instant::now() + Duration::from_secs(1200);
        let code = loop {
            if let Ok(Some(s)) = p.child.try_wait() {
                break s.code();
            }
            if Instant::now() >= until {
                p.kill();
                break None;
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        let text = p.text();
        (code, text)
    }
}

/// The relay table of the run. `quic_in` false is the QUIC defeat run: the endpoint is not declared.
fn relay_table(n: &Names, quic_in: bool) -> Value {
    let buf = 65_536;
    let mut t = vec![
        json!({"name": "pg", "class": "ingress", "to": {"kind": "job_port", "port": 6543},
               "slots": 8, "max_buffer_bytes": buf, "listen_port": n.pg}),
        json!({"name": "pg-health", "class": "health", "to": {"kind": "job_port", "port": 6543},
               "slots": 8, "max_buffer_bytes": buf, "health_paths": ["/"]}),
        json!({"name": "api", "class": "ingress", "to": {"kind": "job_port", "port": 8080},
               "slots": 8, "max_buffer_bytes": buf, "listen_port": n.api}),
        json!({"name": "api-health", "class": "health", "to": {"kind": "job_port", "port": 8080},
               "slots": 8, "max_buffer_bytes": buf, "health_paths": ["/healthz"]}),
        json!({"name": "queue-api", "class": "datagram", "protocol": "quic", "listen_port": WORKER_EGRESS_PORT,
               "to": {"kind": "datagram", "addr": "127.0.0.1", "port": n.quic, "max_packet_bytes": 1500,
                      "max_packets": 1_000_000, "idle_timeout_ms": 600_000},
               "slots": 1, "max_buffer_bytes": buf}),
    ];
    if quic_in {
        t.push(json!({"name": "queue-in", "class": "datagram_ingress", "protocol": "quic", "listen_port": n.quic,
                      "to": {"kind": "job_datagram", "port": 8443, "max_packet_bytes": 1500,
                             "max_packets": 1_000_000, "idle_timeout_ms": 600_000, "max_flows": 16},
                      "slots": 16, "max_buffer_bytes": buf}));
    }
    Value::Array(t)
}

/// The grant a principal's token carries: every name the spec sends, as `grant_for_spec` of the typical run derives
/// it, with the volumes of the broker entries and the lease volume.
fn grant_for(spec: &Value, quic_in: bool) -> Value {
    let mut services = BTreeSet::new();
    let (mut images, mut endpoints, mut mounts) =
        (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    for section in ["services", "jobs"] {
        for w in spec[section].as_array().into_iter().flatten() {
            let name = w["name"].as_str().unwrap_or_default().to_owned();
            if let Some(max) = w["scale"]["max"].as_u64() {
                for i in 1..=max.max(1) * 32 {
                    services.insert(format!("{name}-r{i}"));
                }
            }
            services.insert(name);
            if let Some((_, d)) = w["image"].as_str().and_then(|i| i.split_once('@')) {
                images.insert(d.to_owned());
            }
            for k in ["egress", "ingress"] {
                for e in w[k].as_array().into_iter().flatten() {
                    endpoints.insert(e.as_str().unwrap_or_default().to_owned());
                }
            }
            if let Some(v) = w["volumes"].as_object() {
                mounts.extend(v.keys().cloned());
            }
            if let Some(v) = w["lease_volume"]["volume"].as_str() {
                mounts.insert(v.to_owned());
            }
            for d in w["databases"]
                .as_array()
                .into_iter()
                .flatten()
                .chain(w.get("database"))
            {
                if let Some(v) = d["volume"].as_str() {
                    mounts.insert(v.to_owned());
                }
            }
        }
    }
    endpoints.insert("queue-api".into());
    if !quic_in {
        endpoints.remove("queue-in");
    }
    json!({
        "ops": ["capabilities", "status", "operation", "attest", "pull", "create", "prepare", "activate", "replace", "stop",
                "signal", "exec", "remove", "snapshot", "events", "logs", "acquire_controller", "renew_controller",
                "reserve_replica", "release_replica"],
        "deployments": [DEPLOYMENT],
        "services": services,
        "images": images,
        "endpoints": endpoints,
        "mounts": mounts,
        "profiles": ["native-service", "native-worker"],
        "tiers": ["grant"],
        "ceilings": {"memory_bytes": 1u64 << 40, "cpus": 64_000, "pids": 65_536,
                     "disk_bytes": 1u64 << 40, "wall_clock_secs": 86_400},
        "volume_prefixes": [],
        "volume_max_bytes": 4u64 << 30,
        "volume_max_inodes": 1_000_000,
    })
}

fn wait_for(
    what: &str,
    secs: u64,
    mut f: impl FnMut() -> Option<String>,
) -> Result<String, String> {
    let until = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f() {
            return Ok(v);
        }
        if Instant::now() >= until {
            return Err(format!("timed out after {secs} s waiting for {what}"));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// One HTTP/1.1 exchange on loopback. `(status, body)`.
fn http(method: &str, port: u16, path: &str, body: &str) -> Result<(u16, String), String> {
    let mut s = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_secs(10),
    )
    .map_err(|e| format!("connect: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    s.set_write_timeout(Some(Duration::from_secs(20))).unwrap();
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: api.internal\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .map_err(|e| format!("write: {e}"))?;
    let mut text = String::new();
    s.read_to_string(&mut text)
        .map_err(|e| format!("read: {e}"))?;
    let status = text
        .split(' ')
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| format!("no status line: {text:?}"))?;
    let body = text
        .split_once("\r\n\r\n")
        .map_or("", |(_, b)| b)
        .to_owned();
    Ok((status, body))
}

fn ccsd_ctl(sock: &Path, ctl: &Path, args: &[&str], stdin: &[u8]) -> Result<String, String> {
    let mut child = Command::new(ctl)
        .arg("--socket")
        .arg(sock)
        .args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ccsd-ctl: {e}"))?;
    let mut input = child.stdin.take().unwrap();
    let _ = input.write_all(stdin);
    drop(input);
    let o = child.wait_with_output().map_err(|e| e.to_string())?;
    let out = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    if o.status.success() {
        Ok(out)
    } else {
        Err(format!("ccsd-ctl {args:?}: {out}"))
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The whole run. Every step prints its line. The first refusal ends the run.
fn run_reference(tag: &str, opts: Opts) -> (Run, Result<(), Stopped>) {
    let dir = Dir::new(&format!("nr{tag}"));
    let root = dir.0.clone();
    let log_file = root.join("run.log");
    let fastenv = target_dir().join("debug/fastenv");
    let mut run = Run {
        log: Vec::new(),
        log_file,
        _root: dir,
        kept: None,
        captures: None,
        opts,
        names: Names {
            root: root.clone(),
            registry: "127.0.0.1:5000".into(),
            quic: free_port(),
            pg: free_port(),
            api: free_port(),
            api_image: None,
            worker_image: None,
        },
        scheduler: None,
        admin_broker: None,
        ccsd: None,
        seal: None,
        serve: Vec::new(),
        cfg: None,
        registry: None,
        fastenv,
        scheduler_started: None,
        admin_pw: String::new(),
    };
    let result = steps(&mut run);
    (run, result)
}

fn steps(run: &mut Run) -> Result<(), Stopped> {
    run.step("build", step_build)?;
    run.step("registry", step_registry)?;
    run.step("serve", step_serve)?;
    run.step("volumes", step_volumes)?;
    run.step("ccsd", step_ccsd)?;
    run.step("database", step_database)?;
    run.step("lock-down", step_lock_down)?;
    run.step("deploy", step_deploy)?;
    run.step("http", step_http)?;
    run.step("quic-task", step_quic_task)?;
    run.step("scheduler-renewal", step_scheduler_renewal)?;
    run.step("stop", step_stop)?;
    run.step("cleanup", step_cleanup)?;
    Ok(())
}

fn step_build(run: &mut Run) -> Step {
    let root = run.root();
    fs::create_dir_all(root.join("melt")).map_err(|e| e.to_string())?;
    write_inputs(&root);
    let sha = sha256_prefix(LAUNCHER);
    run.say(format!("launcher {LAUNCHER} sha256 {sha}"));
    let first = root.join("first.yaml");
    write_spec(&first, &run.names.spec());
    let (api, worker) = static_bins();
    let layouts = root.join("layouts");
    let api_d = build_image(&api, &layouts.join("api"), &first, REPO_API)?;
    let worker_d = build_image(&worker, &layouts.join("worker"), &first, REPO_WORKER)?;
    run.names.api_image = Some((layouts.join("api"), api_d));
    run.names.worker_image = Some((layouts.join("worker"), worker_d));
    // The shipped binaries this run starts, built into this test's own target directory.
    for (package, bin) in [
        ("fastenv-cli", "fastenv"),
        ("ccsd-core", "ccsd"),
        ("ccsd-core", "ccsd-ctl"),
        ("ccsd-core", "ccsd-pg-broker"),
        ("ccsd-core", "ccsd-seal-service"),
    ] {
        workspace_bin(package, bin);
    }
    Ok(())
}

fn step_registry(run: &mut Run) -> Step {
    let root = run.root();
    let mut c = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak());
    c.args(["registry", "serve", "--listen", "127.0.0.1:0", "--store"])
        .arg(root.join("registry"));
    let p = Proc::spawn("registry", c, &root.join("registry.log"));
    let host = wait_for("`melt registry serve` to print its address", 30, || {
        p.text()
            .lines()
            .find_map(|l| l.strip_prefix("listening: ").map(str::to_owned))
    })?;
    run.names.registry = host;
    run.registry = Some(p);
    Ok(())
}

fn step_serve(run: &mut Run) -> Step {
    let root = run.root();
    let n = &run.names;
    let registry = n.registry.clone();
    let spec = n.spec();
    let image =
        melt_runtime::ImageRef::parse(melt_runtime::testpg::IMAGE).map_err(|e| e.to_string())?;
    let pg_repo = format!(
        "{registry}/{}",
        image.repository().ok_or("no postgres repository")?
    );
    let repos = vec![
        format!("{registry}/reference/api"),
        format!("{registry}/reference/worker"),
        pg_repo,
    ];
    let quic_in = !run.opts.drop_quic_ingress;
    // The record of a run that proves `native-service` for this launcher, which the profile of the spec needs.
    let evidence = root.join("evidence");
    let rec = Command::new(&run.fastenv)
        .arg("record-profile")
        .arg("--out")
        .arg(&evidence)
        .output()
        .map_err(|e| e.to_string())?;
    fs::write(
        root.join("record-profile.log"),
        [&rec.stdout[..], &rec.stderr[..]].concat(),
    )
    .map_err(|e| e.to_string())?;
    if !rec.status.success() {
        return Err(format!(
            "fastenv record-profile exited {:?}: {}{}",
            rec.status.code(),
            String::from_utf8_lossy(&rec.stdout),
            String::from_utf8_lossy(&rec.stderr)
        ));
    }
    let evidence_file = String::from_utf8_lossy(&rec.stdout).trim().to_owned();
    let grant = grant_for(&spec, quic_in);
    let mut deploy = grant.clone();
    deploy["volume_prefixes"] = json!(["pg"]);
    // Each principal registers the volumes its own jobs mount: the replicas' lease volume is the scheduler's.
    let mut sched = grant;
    sched["volume_prefixes"] = json!(["lease"]);
    // CCSD's receipt key. The server enrolls its public half, and `ccsd --fastenv` signs with it.
    let o = Command::new(ccsd_bin("ccsd-ctl"))
        .args(["receipt-key", "create"])
        .arg(root.join("receipt.key"))
        .output()
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&o.stdout);
    let public_key = text
        .split_whitespace()
        .skip_while(|w| *w != "public_key")
        .nth(1)
        .ok_or_else(|| format!("receipt-key create printed no public_key: {text}"))?;
    let cfg = json!({
        "ccsd": {"issuer_id": ISSUER_ID, "key_epoch": 1, "audience": AUDIENCE, "domain": DOMAIN,
                 "public_key": public_key, "policy_epoch": 1, "prepare_ttl_ms": 60_000,
                 "watchers": [WATCHER]},
        "state_dir": root.join("op"),
        // Named after this run's own root, so runs in one test process never share a cgroup.
        "cgroup_root": format!("fe-{}", root.file_name().ok_or("no root name")?.to_string_lossy()),
        "images": {
            "cache_dir": root.join("cache"), "node_registry": format!("http://{registry}"),
            "policy_revision": 1,
            "principals": {DEPLOY: repos, SCHEDULER: repos},
            "max_bytes": 4u64 << 30, "max_files": 400_000, "max_secs": 600,
        },
        "volumes": {"dir": root.join("volumes")},
        "capture": {"max_raw_bytes": 1u64 << 20},
        "worker_max": {"worker": 2},
        "relay": relay_table(&run.names, quic_in),
        "controllers": {DEPLOY: deploy, SCHEDULER: sched},
        "profile_evidence": evidence_file,
    });
    fs::create_dir_all(root.join("volumes")).map_err(|e| e.to_string())?;
    fs::write(root.join("op.json"), cfg.to_string()).map_err(|e| e.to_string())?;
    let (spool, links) = (root.join("op/state/logs"), root.join("job-output"));
    run.captures = Some(Ticker::start(Duration::from_millis(20), move || {
        link_captures(&spool, &links)
    }));
    let (op, v1) = (root.join("op.json"), root.join("v1.sock"));
    let spawn = |args: &[&str], log: &str| {
        let mut c = Command::new(&run.fastenv);
        c.args(args);
        Proc::spawn(log, c, &root.join(format!("{log}.log")))
    };
    let (ops, v1s) = (op.to_str().unwrap(), v1.to_str().unwrap());
    let mut serve = spawn(
        &["serve", "--wire-config", ops, "--wire-socket", v1s],
        "serve",
    );
    let dog = spawn(&["watchdog", "--wire-config", ops], "watchdog");
    let operator =
        operator_socket(&OperatorConfig::parse(&cfg.to_string()).map_err(|e| e.to_string())?);
    let started = Instant::now();
    let r = wait_for("fastenv serve to bind its sockets", 60, || {
        (operator.exists() && v1.exists()).then(|| "ok".to_owned())
    });
    if let Err(e) = r {
        return Err(format!("{e}: {}", serve.text()));
    }
    if !serve.alive() {
        return Err(format!("fastenv serve exited: {}", serve.text()));
    }
    // Recovery marks the authority ready a moment after the sockets open.
    std::thread::sleep(Duration::from_millis(500));
    run.say(format!(
        "serve: sockets bound after {:?}",
        started.elapsed()
    ));
    run.cfg = Some(cfg);
    run.serve = vec![serve, dog];
    Ok(())
}

fn step_volumes(run: &mut Run) -> Step {
    // A volume belongs to the principal that registers it, and only that principal's jobs mount it. The scheduler
    // creates the worker replicas, so the lease volume is the scheduler's.
    for (id, scope, shared, owner) in [
        ("pgdata", "reference/postgres", false, DEPLOY),
        ("pg-app", "reference/api", true, DEPLOY),
        ("pg-admin", "reference/migrate", true, DEPLOY),
        ("lease", "reference/worker", true, SCHEDULER),
    ] {
        // The operator socket registers a volume only for an enrolled principal, so the command runs enrolled.
        let mut c = Command::new(&run.fastenv);
        c.arg("run-enrolled")
            .arg("--wire-config")
            .arg(run.op_json())
            .args(["--principal", owner, "--out"])
            .arg(run.root().join("token"))
            .arg("--")
            .arg(&run.fastenv);
        c.arg("register-volume")
            .arg("--wire-config")
            .arg(run.op_json())
            .args(["--principal", owner, "--id", id, "--scope", scope]);
        if shared {
            c.arg("--shared-readonly");
        }
        c.args(["--byte-budget", "2147483648", "--inode-budget", "100000"]);
        let o = c.output().map_err(|e| e.to_string())?;
        if !o.status.success() {
            return Err(format!(
                "register-volume {id}: {}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ));
        }
        run.say(String::from_utf8_lossy(&o.stdout).trim().to_owned());
    }
    Ok(())
}

/// A new file only this uid reads.
fn private_file(path: &Path, text: &str) -> Result<(), String> {
    fs::write(path, text)
        .and_then(|()| fs::set_permissions(path, fs::Permissions::from_mode(0o600)))
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn ccsd_bin(name: &str) -> PathBuf {
    target_dir().join("debug").join(name)
}

/// The policy of "Operator order for a new host" (`deploy.md`, step 3), with one UID as every operator. CCSD applies
/// every rule that matches a request. Both session rules are limited to the brokers' upstream, which the session of
/// `initdb` names too, as the spec's `scram_verifier` destination. The `release` rule lets `melt deploy` have a SCRAM verifier of that path for `initdb`, never the password.
fn policy_json(id: &[u8; 16], upstream: &str) -> String {
    let session = |id: &str, paths: Value| {
        json!({"id": id, "kind": "allow", "actions": ["authorize"], "uids": [me()], "paths": paths,
               "tiers": [1], "max_local_lifetime_secs": 3600, "scopes": [SCOPE],
               "delivery_modes": ["ccsd-proxy"]})
    };
    let mut app = session(
        "db",
        json!(["/melt/db/app_rw", "/melt/db/app_rw-rotation-admin"]),
    );
    app["destinations"] = json!([upstream]);
    let mut admin = session("admin", json!([PG_ADMIN_PATH]));
    admin["destinations"] = json!([upstream]);
    json!({"store_id": hex(id), "policy_epoch": 1, "roster_epoch": 1, "rules": [
        {"id": "rot", "kind": "allow", "actions": ["rotate"], "uids": [me()], "paths": ["/melt/db/app_rw"],
         "tiers": [1]},
        app,
        admin,
        {"id": "bootstrap", "kind": "allow", "actions": ["release"], "uids": [me()], "paths": [PG_ADMIN_PATH],
         "tiers": [1], "delivery_modes": ["scram-verifier"]},
    ]})
    .to_string()
}

fn step_ccsd(run: &mut Run) -> Step {
    let root = run.root();
    let sock = root.join("ccsd.sock");
    let store = root.join("ccsd-store");
    fs::create_dir_all(&store).map_err(|e| e.to_string())?;
    let ctl = ccsd_bin("ccsd-ctl");
    let upstream = format!("127.0.0.1:{}", run.names.pg);
    // No software seal is left: the store's KEK lives in a seal service (feature `ccsd-software-seal-retired`, ccsd
    // ADR 0022), started first and kept for the run.
    let seal_sock = root.join("seal.sock");
    let mut c = Command::new(ccsd_bin("ccsd-seal-service"));
    c.env_clear()
        .arg("--dir")
        .arg(root.join("seal"))
        .arg("--socket")
        .arg(&seal_sock);
    let seal = Proc::spawn("ccsd-seal-service", c, &root.join("seal.log"));
    let seal_key = wait_for("the seal service to listen", 60, || {
        let t = seal.text();
        t.contains("listening on").then(|| {
            t.lines()
                .find_map(|l| l.strip_prefix("ccsd-seal-service: public key "))
                .map(|k| k.trim().to_owned())
                .unwrap_or_default()
        })
    })?;
    run.seal = Some(seal);
    let seal_flags = [
        "--seal-service".to_string(),
        seal_sock.display().to_string(),
        "--seal-service-uid".to_string(),
        me().to_string(),
        "--seal-service-key".to_string(),
        seal_key,
    ];
    let start = |extra: &[String], log: &str| -> Result<Proc, String> {
        let mut c = Command::new(ccsd_bin("ccsd"));
        c.env_clear()
            .arg("--socket")
            .arg(&sock)
            .args(["--allow-uid", &me().to_string(), "--store"])
            .arg(store.join("s"))
            .args(&seal_flags)
            .args(extra);
        let p = Proc::spawn("ccsd", c, &root.join(log));
        wait_for("ccsd to listen", 60, || {
            p.text().contains("listening on").then(|| "ok".to_owned())
        })?;
        Ok(p)
    };
    let mut first = start(
        &["--create-store".into(), "--admin".into(), me().to_string()],
        "ccsd-create.log",
    )?;
    let created = first
        .text()
        .lines()
        .find(|l| l.contains("created store"))
        .map(str::to_owned)
        .ok_or("ccsd printed no created store line")?;
    let id_hex = created.rsplit(' ').next().unwrap().to_owned();
    let mut id = [0u8; 16];
    for (i, b) in id.iter_mut().enumerate() {
        *b = u8::from_str_radix(&id_hex[2 * i..2 * i + 2], 16).map_err(|e| e.to_string())?;
    }
    let policy = store.join("policy.json");
    fs::write(&policy, policy_json(&id, &upstream)).map_err(|e| e.to_string())?;
    ccsd_ctl(
        &sock,
        &ctl,
        &["policy", "apply", policy.to_str().unwrap()],
        b"",
    )?;
    // The Postgres administrator's password goes in on standard input, never as an argument, a file or the
    // environment of any process. `initdb` gets only CCSD's verifier of it.
    let mut pw = [0u8; 24];
    getrandom::fill(&mut pw).unwrap();
    run.admin_pw = hex(&pw);
    ccsd_ctl(
        &sock,
        &ctl,
        &[
            "vault",
            "import",
            "--path",
            PG_ADMIN_PATH,
            "--owner-uid",
            &me().to_string(),
            "--tier",
            "1",
            "--provider",
            PG_PROVIDER,
        ],
        format!("{}\n", hex(&pw)).as_bytes(),
    )?;
    first.terminate(30).ok_or("the first ccsd did not stop")?;
    let _ = fs::remove_file(&sock);
    let extra = vec![
        "--store-id".to_string(),
        id_hex,
        "--admin".to_string(),
        me().to_string(),
        "--pg-broker".to_string(),
        format!("{}={PG_PROVIDER}", me()),
        "--rotation-provider".to_string(),
        PG_PROVIDER.to_string(),
    ];
    // The daemon watches the shipped server. Its token is issued to its own process, after it started.
    let (token, file) = (root.join("ccsd.token"), root.join("ccsd-fastenv.json"));
    private_file(&token, "pending\n")?;
    let enrollment = json!({
        "socket": root.join("v1.sock"), "peer_uid": me(), "token_file": token,
        "receipt_key_file": root.join("receipt.key"), "domain": DOMAIN, "audience": AUDIENCE,
        "issuer_id": ISSUER_ID, "key_epoch": 1,
    });
    private_file(&file, &enrollment.to_string())?;
    let mut extra = extra;
    extra.extend(["--fastenv".to_string(), file.display().to_string()]);
    let daemon = start(&extra, "ccsd.log")?;
    let o = Command::new(&run.fastenv)
        .arg("issue-watcher-token")
        .arg("--wire-config")
        .arg(run.op_json())
        .args([
            "--principal",
            WATCHER,
            "--pid",
            &daemon.child.id().to_string(),
            "--out",
        ])
        .arg(&token)
        .output()
        .map_err(|e| e.to_string())?;
    if !o.status.success() {
        return Err(format!(
            "issue-watcher-token: {}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        ));
    }
    wait_for("ccsd to adopt its fastenv watcher token", 30, || {
        daemon
            .text()
            .contains("--fastenv: adopted the new watcher token")
            .then(|| "ok".to_owned())
    })
    .map_err(|e| format!("{e}: {}", daemon.text()))?;
    run.ccsd = Some(daemon);
    Ok(())
}

/// The administrator's broker, on the database, in the volume `pg-admin`: the operator's step between the two
/// deploys. It serves the `migrate` job and `melt deploy`'s own provisioning.
fn start_admin_broker(run: &mut Run) -> Step {
    let root = run.root();
    let sock = root.join("ccsd.sock");
    let ctl = ccsd_bin("ccsd-ctl");
    let upstream = format!("127.0.0.1:{}", run.names.pg);
    let digest = format!("sha256:{}", hex(&ADMIN_DIGEST));
    // `session keep` binds the session, runs the broker on it and renews it, as the operator order says.
    let mut c = Command::new(ctl);
    c.env_clear()
        .arg("--socket")
        .arg(&sock)
        .args(["session", "keep", "--workload", "pg-admin"])
        .args(["--uid", &me().to_string(), "--path", PG_ADMIN_PATH])
        .args(["--destination", &upstream, "--digest", &digest])
        .args(["--scope", SCOPE, "--lifetime-secs", "60", "--"])
        .arg(ccsd_bin("ccsd-pg-broker"))
        .arg("--core-socket")
        .arg(&sock)
        .args(["--broker-uid", &me().to_string()])
        .arg("--socket-dir")
        .arg(root.join("volumes/data/pg-admin"))
        .args(["--socket-number", "6572"])
        .args(["--upstream", &upstream])
        .args(["--path", PG_ADMIN_PATH, "--database", "postgres"])
        .args(["--role", "app_admin", "--scope", SCOPE]);
    let p = Proc::spawn("admin-broker", c, &root.join("admin-broker.log"));
    wait_for("the administrator's broker to listen", 60, || {
        p.text().contains("listening on").then(|| "ok".to_owned())
    })?;
    run.admin_broker = Some(p);
    Ok(())
}

/// What Postgres answers a login on its wire that sends no password: the first message after the startup message.
/// `Ok(None)` is a login it accepted. `Ok(Some(mechanisms))` is a demand for SASL authentication.
fn login_without_password(port: u16) -> Result<Option<String>, String> {
    let mut s = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_secs(10),
    )
    .map_err(|e| format!("connect: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let mut body = Vec::new();
    body.extend_from_slice(&196_608u32.to_be_bytes());
    for kv in ["user", "app_admin", "database", "postgres"] {
        body.extend_from_slice(kv.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut msg = ((body.len() + 4) as u32).to_be_bytes().to_vec();
    msg.extend(body);
    s.write_all(&msg).map_err(|e| e.to_string())?;
    let mut head = [0u8; 5];
    s.read_exact(&mut head).map_err(|e| format!("read: {e}"))?;
    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    let mut payload = vec![0u8; len.saturating_sub(4).min(4096)];
    s.read_exact(&mut payload)
        .map_err(|e| format!("read: {e}"))?;
    let text = |from: usize| {
        String::from_utf8_lossy(payload.get(from..).unwrap_or_default())
            .replace('\0', " ")
            .trim()
            .to_owned()
    };
    match (head[0], payload.get(..4)) {
        (b'R', Some([0, 0, 0, 0])) => Ok(None),
        (b'R', Some([0, 0, 0, 10])) => Ok(Some(text(4))),
        (kind, _) => Err(format!(
            "the server answered {:?}: {:?}",
            char::from(kind),
            text(0)
        )),
    }
}

/// A login as the administrator with `password`, over the Postgres ingress.
fn admin_login(run: &Run, password: &str) -> Result<(), String> {
    melt_pg::Connection::connect(&melt_pg::ConnectOptions {
        host: "127.0.0.1".into(),
        port: run.names.pg,
        user: "app_admin".into(),
        password: melt_core::Redacted::new(password.to_owned()),
        database: "postgres".into(),
        timeout: Some(Duration::from_secs(20)),
        statement_timeout: None,
    })
    .and_then(|mut c| c.batch_execute("select 1").map(|_| ()))
    .map_err(|e| e.to_string())
}

/// The sample Postgres is locked down: it demands SCRAM-SHA-256 of a login, refuses one with an empty password and one
/// with another password, takes the password CCSD holds, and its `pg_hba.conf` names no other method.
fn step_lock_down(run: &mut Run) -> Step {
    let port = run.names.pg;
    let mut asked = Err("not asked".to_owned());
    wait_for("Postgres to answer a login through its ingress", 60, || {
        asked = login_without_password(port);
        asked.is_ok().then(String::new)
    })
    .map_err(|e| format!("{e}: {asked:?}"))?;
    match asked? {
        None => return Err("Postgres accepted a login without a password".into()),
        Some(m) if m.starts_with("SCRAM-SHA-256") => run.say(format!(
            "lock-down: a login without a password is asked for {m}"
        )),
        Some(m) => return Err(format!("Postgres offers {m:?}, not SCRAM-SHA-256")),
    }
    for (what, password) in [("an empty", ""), ("a wrong", "not-the-password")] {
        match admin_login(run, password) {
            Ok(()) => return Err(format!("Postgres accepted a login with {what} password")),
            // 28P01 is `invalid_password`.
            Err(e) if e.contains("28P01") || e.contains("password authentication failed") => run
                .say(format!(
                    "lock-down: a login with {what} password is refused: {e}"
                )),
            Err(e) => {
                return Err(format!(
                    "a login with {what} password failed another way: {e}"
                ))
            }
        }
    }
    admin_login(run, &run.admin_pw)
        .map_err(|e| format!("the password CCSD holds does not log in: {e}"))?;
    let hba = run.root().join("volumes/data/pgdata/pg_hba.conf");
    let text = fs::read_to_string(&hba).map_err(|e| format!("{}: {e}", hba.display()))?;
    let rules: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    if rules.is_empty() || !rules.iter().all(|l| l.ends_with("scram-sha-256")) {
        return Err(format!("pg_hba.conf allows another method: {rules:?}"));
    }
    run.say(format!(
        "lock-down: the password CCSD holds logs in, and all {} pg_hba rules are scram-sha-256",
        rules.len()
    ));
    Ok(())
}

/// A spec of the run as it is deployed: with the change a defeat run makes to `initdb`.
fn deployed(run: &Run, mut spec: Value) -> Result<Value, String> {
    if run.opts.trust_auth {
        let initdb = spec["jobs"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .find(|w| w["name"] == "initdb")
            .ok_or("no initdb job")?;
        let script = initdb["entrypoint"][2]
            .as_str()
            .ok_or("initdb has no script")?;
        if !script.contains("--auth=scram-sha-256") {
            return Err(format!("initdb names no --auth=scram-sha-256: {script}"));
        }
        let trusting = script.replace("--auth=scram-sha-256", "--auth=trust");
        initdb["entrypoint"][2] = trusting.into();
    }
    Ok(spec)
}

/// Phase one: Postgres alone ("Operator order for a new host", step 5). `initdb` gets CCSD's verifier of the admin
/// password at its activation.
fn step_database(run: &mut Run) -> Step {
    let db = run.root().join("database.yaml");
    write_spec(&db, &deployed(run, run.names.database_spec())?);
    let (code, text) = run.melt_deploy(&["deploy", db.to_str().unwrap()], "deploy-db");
    if code != Some(0) {
        return Err(format!("phase one `melt deploy` exited {code:?}: {text}"));
    }
    if !text.contains("job initdb: ran to exit 0") {
        return Err(format!("phase one ran no initdb: {text}"));
    }
    Ok(())
}

/// The administrator's broker, then phase two: the whole spec.
fn step_deploy(run: &mut Run) -> Step {
    let root = run.root();
    // `melt deploy` looks for ccsd-pg-broker beside itself.
    assert!(ccsd_bin("ccsd-pg-broker").is_file());
    start_admin_broker(run).map_err(|e| format!("the administrator's broker: {e}"))?;
    let mut spec = deployed(run, run.names.spec())?;
    if run.opts.drop_quic_ingress {
        let api = spec["services"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|w| w["name"] == "api")
            .unwrap();
        api["ingress"] = json!(["api"]);
    }
    if run.opts.fail_migrate {
        let migrate = spec["jobs"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|w| w["name"] == "migrate")
            .unwrap();
        migrate["env"]["REF_APP_GROUP"] = json!(FORCED_EXIT_GROUP);
    }
    write_spec(&root.join("deploy.yaml"), &spec);
    run.say("deploy: phase two, the whole spec".into());
    let (code, text) = run.melt_deploy(
        &["deploy", root.join("deploy.yaml").to_str().unwrap()],
        "deploy-full",
    );
    if code != Some(0) {
        return Err(format!("`melt deploy` exited {code:?}: {text}"));
    }
    for want in ["api: healthy", "job migrate: ran to exit 0"] {
        if !text.contains(want) {
            return Err(format!("`melt deploy` exited 0 without {want:?}: {text}"));
        }
    }
    Ok(())
}

fn step_http(run: &mut Run) -> Step {
    let port = run.names.api;
    for i in 1..=300 {
        let (status, body) = http("GET", port, "/healthz", "")
            .map_err(|e| format!("/healthz request {i} of 300: {e}"))?;
        if status != 200 {
            return Err(format!(
                "/healthz request {i} of 300 answered {status}: {body}"
            ));
        }
    }
    Ok(())
}

/// The controller client the scheduler's own identity gives, over QUIC from this process.
fn pending(run: &Run) -> Result<u64, String> {
    let read = |n: &str| fs::read(run.root().join("pki").join(n)).map_err(|e| e.to_string());
    let id = melt_quic::Identity::from_pem(&read("ctl.pem")?, &read("ctl.key")?)
        .map_err(|e| e.to_string())?;
    let trust = melt_quic::Trust::from_ca_pem(&read("ca.pem")?).map_err(|e| e.to_string())?;
    let addr: SocketAddr = format!("127.0.0.1:{}", run.names.quic).parse().unwrap();
    let c = melt_worker::QuicControllerClient::connect(
        addr,
        run.opts.quic_name,
        &id,
        &trust,
        "reference",
    )
    .map_err(|e| format!("QUIC connect to the queue API at {addr}: {e}"))?;
    c.pending("worker")
        .map_err(|e| format!("the queue API at {addr} over QUIC answered nothing: {e:?}"))
}

/// What it means that the queue API on UDP loopback port `port` did not answer, for the `error` of the last call.
/// Only a connect that timed out on a port nothing holds is the missing QUIC ingress. Every other failure, such as a
/// certificate refused or a relay that holds the port and carries nothing, is named as another one.
fn quic_refusal(port: u16, error: &str) -> String {
    let free = UdpSocket::bind(("127.0.0.1", port)).is_ok();
    if free && error.contains("quic connect error: timed out") {
        format!("{NO_QUIC_INGRESS} 127.0.0.1:{port}: {error}")
    } else {
        let held = if free { "free" } else { "held" };
        format!("the QUIC call failed another way, with UDP 127.0.0.1:{port} {held}: {error}")
    }
}

#[test]
fn a_quic_failure_is_the_missing_ingress_only_when_nothing_listens_and_the_connect_times_out() {
    let timed_out = "Transient(\"quic connect error: timed out\")";
    let held = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
    let port = held.local_addr().unwrap().port();
    assert!(!quic_refusal(port, timed_out).starts_with(NO_QUIC_INGRESS));
    drop(held);
    assert!(quic_refusal(port, timed_out).starts_with(NO_QUIC_INGRESS));
    for other in [
        "Transient(\"quic connect error: invalid peer certificate: NotValidForName\")",
        "Transient(\"quic stream closed: connection lost\")",
        "Rejected(\"forbidden_caller\")",
    ] {
        let named = quic_refusal(port, other);
        assert!(!named.starts_with(NO_QUIC_INGRESS), "{named}");
    }
}

fn enqueue(run: &Run, key: &str, hold_ms: u64, follow_up: bool) -> Result<String, String> {
    let body = json!({"key": key, "hold_ms": hold_ms, "follow_up": follow_up}).to_string();
    let (status, text) = http("POST", run.names.api, "/tasks", &body)?;
    if status != 200 {
        return Err(format!("POST /tasks answered {status}: {text}"));
    }
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("{e}: {text}"))?;
    v["id"]
        .as_str()
        .map(str::to_owned)
        .ok_or(format!("no id: {text}"))
}

/// The api's view of task `id`.
fn task(run: &Run, id: &str) -> Option<Value> {
    let (s, body) = http("GET", run.names.api, &format!("/tasks/{id}"), "").ok()?;
    (s == 200).then(|| serde_json::from_str(&body).ok())?
}

/// Wait for task `id` to complete, and return the api's view of it.
fn completed(run: &Run, id: &str, secs: u64) -> Result<Value, String> {
    wait_for(&format!("task {id} to complete"), secs, || {
        task(run, id)
            .filter(|t| t["status"] == "completed")
            .map(|t| t.to_string())
    })
    .map(|t| serde_json::from_str(&t).unwrap())
}

fn scheduler_log(run: &Run) -> String {
    run.scheduler.as_ref().map(Proc::text).unwrap_or_default()
}

fn step_quic_task(run: &mut Run) -> Step {
    // The task asks its worker for a follow-up, which the worker asks the api to enqueue over QUIC.
    let id = enqueue(run, "first", 0, true)?;
    // The queue API answers a controller over QUIC through the relay, from outside the host's jobs.
    // The first failure is the one reported: the relay keeps a flow for each attempt, so a later one may fail only
    // because the relay has no flow left.
    let mut first = None;
    let n = wait_for("the queue API to answer over QUIC", 120, || {
        pending(run)
            .map_err(|e| {
                first.get_or_insert(e);
            })
            .ok()
            .map(|n| n.to_string())
    })
    .map_err(|e| {
        let state = task(run, &id).map(|t| t["status"].to_string());
        let why = quic_refusal(run.names.quic, first.as_deref().unwrap_or_default());
        format!("{why}; {e}: task {id} is {state:?}, never claimed")
    })?;
    run.say(format!(
        "quic-task: the queue API answered over QUIC, {n} pending"
    ));
    // The scheduler is the consumer's own process: enrolled, renewing, with a short token. It renews in every run, so
    // this step never depends on the tasks finishing within one token's lifetime.
    let spec = run.root().join("scheduler.yaml");
    let mut v: Value =
        serde_saphyr::from_str(&fs::read_to_string(run.root().join("deploy.yaml")).unwrap())
            .unwrap();
    v["fastenv"]["token_file"] = run.root().join("sched-token").display().to_string().into();
    write_spec(&spec, &v);
    let log = run.root().join("scheduler.log");
    let melt = &*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak();
    let p = run.enrolled(
        SCHEDULER,
        "sched-token",
        true,
        Some(SCHEDULER_TOKEN_SECS),
        &[melt, "deploy", "scheduler", spec.to_str().unwrap()],
        &log,
    );
    run.scheduler = Some(p);
    run.scheduler_started = Some(Instant::now());
    let late = |e: String| format!("{e}; scheduler log:\n{}", scheduler_log(run));
    let first = completed(run, &id, 240).map_err(late)?;
    let next = first["follow_up"]
        .as_str()
        .ok_or_else(|| late(format!("task {id} completed with no follow-up: {first}")))?
        .to_owned();
    completed(run, &next, 120).map_err(late)?;
    run.say(format!(
        "quic-task: a worker replica completed {id}, and then {next}, which the api enqueued over QUIC"
    ));
    if !scheduler_log(run).contains("worker: started") {
        return Err(format!(
            "no replica was started by the scheduler:\n{}",
            scheduler_log(run)
        ));
    }
    Ok(())
}

fn started(log: &str) -> BTreeSet<String> {
    log.lines()
        // Each scheduler line starts with a UTC timestamp and a space.
        .filter_map(|l| {
            let want = "worker: started ";
            l.strip_prefix(want)
                .or_else(|| l.split_once(' ')?.1.strip_prefix(want))
        })
        .map(str::to_owned)
        .collect()
}

/// The renewal defeat: turn the renewal of the scheduler's token off, and return a time by which every token the
/// scheduler can read has lapsed. `fastenv run-enrolled --renew` is the scheduler's parent and renews from outside
/// it, so SIGSTOP on that one process leaves the scheduler running on the last token written.
fn stop_renewal(run: &mut Run) -> Result<Instant, String> {
    let pid = run
        .scheduler
        .as_ref()
        .ok_or("the scheduler was never started")?
        .child
        .id();
    // SAFETY: kill on the pid of our own child, which is not reaped.
    if unsafe { libc::kill(pid as i32, libc::SIGSTOP) } != 0 {
        return Err(format!(
            "SIGSTOP to run-enrolled: {}",
            std::io::Error::last_os_error()
        ));
    }
    // The state follows the command name in parentheses. `T` is stopped.
    wait_for("run-enrolled to stop", 10, || {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat.rsplit_once(") ")?.1.starts_with('T').then(String::new)
    })?;
    let after = run.scheduler_started.map_or(0, |t| t.elapsed().as_secs());
    run.say(format!(
        "scheduler-renewal: renewal turned off {after} s after the scheduler started"
    ));
    // A token is written only by the process now stopped, so none is younger than this moment.
    Ok(Instant::now() + Duration::from_secs(SCHEDULER_TOKEN_SECS + 5))
}

fn step_scheduler_renewal(run: &mut Run) -> Step {
    let t0 = run
        .scheduler_started
        .ok_or("the scheduler was never started")?;
    // The first token lapsed at 60 s. Ask for work only past 90 s, when the idle replicas have drained, so the work
    // needs a replica the scheduler starts then.
    let mut at = t0 + Duration::from_secs(90);
    if !run.opts.renew {
        at = at.max(stop_renewal(run)?);
    }
    std::thread::sleep(at.saturating_duration_since(Instant::now()));
    let before = started(&scheduler_log(run));
    let mut ids = Vec::new();
    for i in 0..3 {
        ids.push(enqueue(run, &format!("late-{i}"), 6000, false)?);
    }
    let seen = wait_for("a second replica", 120, || {
        let log = scheduler_log(run);
        if log.contains("grant-expired") {
            return Some("grant-expired".to_owned());
        }
        started(&log).difference(&before).next().cloned()
    });
    let log = scheduler_log(run);
    match seen {
        Ok(s) if s == "grant-expired" => Err(format!(
            "the scheduler was refused grant-expired after its first token lapsed:\n{log}"
        )),
        Ok(replica) => {
            for id in &ids {
                completed(run, id, 240).map_err(|e| format!("{e}; scheduler log:\n{log}"))?;
            }
            run.say(format!(
                "scheduler-renewal: {replica} started {} s after the scheduler, with {} replicas started before",
                t0.elapsed().as_secs(),
                before.len()
            ));
            Ok(())
        }
        Err(e) => {
            if log.contains("grant-expired") {
                Err(format!(
                    "the scheduler was refused grant-expired after its first token lapsed:\n{log}"
                ))
            } else {
                Err(format!("{e}; scheduler log:\n{log}"))
            }
        }
    }
}

fn step_stop(run: &mut Run) -> Step {
    let spec = run.root().join("deploy.yaml");
    // A replica is working when the stop arrives, so the stop has a replica and a live claim to end.
    let busy = enqueue(run, "at-stop", 6000, false)?;
    wait_for("a replica to claim the task before the stop", 120, || {
        task(run, &busy)
            .filter(|t| t["status"] != "pending" && t["status"] != "completed")
            .map(|t| t.to_string())
    })?;
    let (code, text) = run.melt_deploy(&["deploy", "stop", spec.to_str().unwrap()], "stop");
    if code != Some(0) {
        return Err(format!("`melt deploy stop` exited {code:?}: {text}"));
    }
    let sched = run.scheduler.as_mut().ok_or("no scheduler")?;
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(Some(s)) = sched.child.try_wait() {
            if s.code() != Some(0) {
                return Err(format!("the scheduler exited {s}: {}", sched.text()));
            }
            break;
        }
        if Instant::now() >= until {
            return Err("the scheduler did not stop within 30 s of the stop request".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    for line in text.lines() {
        run.say(format!("stop: {line}"));
    }
    let log = scheduler_log(run);
    for line in log.lines().rev().take(8).collect::<Vec<_>>().iter().rev() {
        run.say(format!("scheduler: {line}"));
    }
    if !log.contains("worker: every replica is stopped and released") {
        return Err(format!("the scheduler did not end every replica:\n{log}"));
    }
    Ok(())
}

/// The processes in a cgroup and every cgroup under it.
fn cgroup_processes(p: &Path) -> usize {
    fs::read_to_string(p.join("cgroup.procs")).map_or(0, |t| t.lines().count())
        + fs::read_dir(p)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| cgroup_processes(&e.path()))
            .sum::<usize>()
}

/// Every process whose command line names `needle`, other than this one.
fn processes_naming(needle: &str) -> Vec<String> {
    let me = std::process::id().to_string();
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let pid = e.file_name().to_string_lossy().into_owned();
            if pid == me || !pid.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let cmd = fs::read(e.path().join("cmdline")).ok()?;
            let text = String::from_utf8_lossy(&cmd).replace('\0', " ");
            text.contains(needle).then(|| format!("{pid}: {text}"))
        })
        .collect()
}

/// Whether a broker answers on a PostgreSQL socket in the provider volume `volume`.
fn broker_answers(run: &Run, volume: &str) -> bool {
    fs::read_dir(run.root().join("volumes/data").join(volume))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".s.PGSQL"))
        .any(|e| std::os::unix::net::UnixStream::connect(e.path()).is_ok())
}

/// A check, and no cleanup: after `melt deploy stop` no process of the spec remains. What still runs is what this
/// run started itself, as the operator: the registry, `fastenv serve`, `fastenv watchdog`, `ccsd` and the
/// administrator's broker. [`Run`]'s drop ends those after the check.
fn step_cleanup(run: &mut Run) -> Step {
    let root = run.root().display().to_string();
    let cfg = run.cfg.clone().ok_or("no server config")?;
    let placement =
        placement_for(&OperatorConfig::parse(&cfg.to_string()).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    // Every job, service and replica of the spec runs in the server's cgroup root.
    let jobs = cgroup_processes(&placement.root);
    let mut operator: BTreeSet<String> = run
        .serve
        .iter()
        .chain(&run.registry)
        .chain(&run.ccsd)
        .chain(&run.seal)
        .chain(&run.admin_broker)
        .map(|p| p.child.id().to_string())
        .collect();
    // Two servers, the registry, ccsd, its seal service and the administrator's `session keep`.
    if operator.len() != 6 {
        return Err(format!("the run holds {} servers, not 6", operator.len()));
    }
    // The administrator's broker is the one child of the operator's `session keep` command.
    let keeper = run.admin_broker.as_ref().map_or(0, |p| p.child.id());
    let children = fs::read_to_string(format!("/proc/{keeper}/task/{keeper}/children"))
        .map_err(|e| format!("the children of the administrator's command: {e}"))?;
    let [broker] = children.split_whitespace().collect::<Vec<_>>()[..] else {
        return Err(format!("`session keep` runs {children:?}, not one broker"));
    };
    operator.insert(broker.to_owned());
    let leftover: Vec<String> = processes_naming(&root)
        .into_iter()
        .filter(|p| {
            p.split_once(':')
                .is_none_or(|(pid, _)| !operator.contains(pid))
        })
        .collect();
    if jobs != 0 || !leftover.is_empty() {
        return Err(format!(
            "{jobs} job processes and these processes of the spec remain: {leftover:?}"
        ));
    }
    if broker_answers(run, "pg-app") {
        return Err("the broker `melt deploy` started still answers".into());
    }
    if !broker_answers(run, "pg-admin") {
        return Err(
            "the administrator's broker, which is the operator's, no longer answers".into(),
        );
    }
    if let Some(f) = secret_in_the_run(run)? {
        return Err(format!(
            "{} holds the admin password or a verifier",
            f.display()
        ));
    }
    run.say("cleanup: no spec, record or log holds the admin password or a verifier".into());
    run.say(format!(
        "cleanup: no process of the spec remains, and the {} servers of the run and the administrator's broker still run",
        operator.len() - 1
    ));
    Ok(())
}

/// The first file of the run that holds the admin password or a SCRAM verifier, over everything the run wrote but the
/// database's own files, the images and CCSD's encrypted store.
fn secret_in_the_run(run: &Run) -> Result<Option<PathBuf>, String> {
    let skip = ["volumes", "cache", "registry", "ccsd-store", "layouts"];
    let entries = fs::read_dir(run.root()).map_err(|e| e.to_string())?;
    let mut looked = 0;
    for e in entries.flatten() {
        if skip.iter().any(|d| e.file_name() == *d) {
            continue;
        }
        looked += 1;
        for needle in [run.admin_pw.as_str(), "SCRAM-SHA-256$4096:"] {
            let path = e.path();
            let found = if path.is_dir() {
                file_holding(&path, needle)
            } else {
                fs::read(&path)
                    .ok()
                    .filter(|b| String::from_utf8_lossy(b).contains(needle))
                    .map(|_| path)
            };
            if found.is_some() {
                return Ok(found);
            }
        }
    }
    if looked == 0 || run.admin_pw.is_empty() {
        return Err("the secret scan looked at nothing".into());
    }
    Ok(None)
}

fn assert_log_order(log: &[String]) {
    let steps: Vec<&str> = log
        .iter()
        .filter_map(|l| l.strip_prefix("step "))
        .filter_map(|l| l.strip_suffix(": ok"))
        .collect();
    assert_eq!(
        steps,
        [
            "build",
            "registry",
            "serve",
            "volumes",
            "ccsd",
            "database",
            "lock-down",
            "deploy",
            "http",
            "quic-task",
            "scheduler-renewal",
            "stop",
            "cleanup"
        ],
        "{log:#?}"
    );
}

/// The defeat run's check: the forced exit stopped the deploy, and what was kept holds the job's output, the server
/// logs and the record-profile report.
fn assert_forced_exit_evidence(run: &Run, s: &Stopped) {
    assert_eq!(s.step, "deploy", "{}\n{:#?}", s.why, run.log);
    assert!(
        s.why.contains("job migrate: exited with code 1"),
        "{}",
        s.why
    );
    let kept = run.kept.as_ref().expect("the evidence was kept");
    for f in [
        "run.log",
        "serve.log",
        "watchdog.log",
        "registry.log",
        "ccsd.log",
        "admin-broker.log",
        "deploy-full.log",
        "record-profile.log",
        "load.txt",
    ] {
        assert!(kept.join(f).is_file(), "{f} is not in {}", kept.display());
    }
    let report = fs::read_dir(kept.join("evidence"))
        .expect("the record-profile report's directory")
        .flatten()
        .any(|e| e.path().extension().is_some_and(|x| x == "json"));
    assert!(report, "no record-profile report in {}", kept.display());
    // The job's own line. Postgres logs the refused statement too, and its service outlives the job.
    let line = format!("TO \"{FORCED_EXIT_GROUP}\": ERROR");
    let found = file_holding(&kept.join("job-output"), "api: GRANT ")
        .filter(|f| fs::read_to_string(f).is_ok_and(|t| t.contains(&line)));
    assert!(
        found.is_some(),
        "no job output in {} holds the api's refusal of {FORCED_EXIT_GROUP}",
        kept.display()
    );
    println!(
        "defeat: job migrate's output is kept at {}",
        found.unwrap().display()
    );
}

/// The first file under `dir` that holds `needle`.
fn file_holding(dir: &Path, needle: &str) -> Option<PathBuf> {
    fs::read_dir(dir).ok()?.flatten().find_map(|e| {
        let p = e.path();
        if p.is_dir() {
            return file_holding(&p, needle);
        }
        String::from_utf8_lossy(&fs::read(&p).ok()?)
            .contains(needle)
            .then_some(p)
    })
}

#[test]
fn grant_host_the_reference_app_deploys_serves_scales_and_stops() {
    let name = "grant_host_the_reference_app_deploys_serves_scales_and_stops";
    if !host_ready(name) {
        return;
    }
    let on = |name: &str| std::env::var(name).as_deref() == Ok("1");
    let fail_migrate = on("MELT_REFERENCE_DEFEAT_FAIL_MIGRATE");
    let trust_auth = on("MELT_REFERENCE_DEFEAT_TRUST_AUTH");
    let (run, result) = run_reference(
        "ok",
        Opts {
            fail_migrate,
            trust_auth,
            ..Opts::FULL
        },
    );
    if fail_migrate {
        let s = result.expect_err("a run whose migrate job exits 1 must stop");
        assert_forced_exit_evidence(&run, &s);
        panic!("defeat run: the forced migrate exit stopped the run and its evidence is kept");
    }
    if trust_auth {
        let s = result.expect_err("a run whose Postgres trusts every login must stop");
        assert_eq!(s.step, "lock-down", "{}\n{:#?}", s.why, run.log);
        panic!("defeat run: the lock-down step refused: {}", s.why);
    }
    if let Err(s) = result {
        panic!(
            "the run stopped at step {}: {}\n{:#?}",
            s.step, s.why, run.log
        );
    }
    let on_disk = fs::read_to_string(&run.log_file).unwrap();
    let lines: Vec<String> = on_disk.lines().map(str::to_owned).collect();
    assert_log_order(&lines);
    // Nothing failed, so nothing is kept: the run's directory goes, and no ticker makes its `job-output` again.
    let root = run.root();
    drop(run);
    assert!(
        !root.exists(),
        "{} was left under ~/tmp, as {:?}",
        root.display(),
        fs::read_dir(&root).map(|d| d.flatten().map(|e| e.file_name()).collect::<Vec<_>>())
    );
}

#[test]
fn grant_host_defeat_without_the_quic_ingress_the_task_is_never_claimed() {
    let name = "grant_host_defeat_without_the_quic_ingress_the_task_is_never_claimed";
    if !host_ready(name) {
        return;
    }
    // DEFEAT: no `datagram_ingress` endpoint in the relay table, and the api names none.
    // `MELT_REFERENCE_DEFEAT_QUIC_OTHER_FAILURE=1` keeps the ingress and makes this process expect another server
    // name, so the QUIC call fails another way, and this case must then fail.
    let other = std::env::var("MELT_REFERENCE_DEFEAT_QUIC_OTHER_FAILURE").as_deref() == Ok("1");
    let (run, result) = run_reference(
        "q",
        Opts {
            drop_quic_ingress: !other,
            quic_name: if other { "wrong.internal" } else { QUIC_NAME },
            ..Opts::FULL
        },
    );
    let s = result.expect_err("a run whose QUIC call fails must stop");
    assert_eq!(s.step, "quic-task", "{}\n{:#?}", s.why, run.log);
    let want = format!("{NO_QUIC_INGRESS} 127.0.0.1:{}:", run.names.quic);
    assert!(
        s.why.starts_with(&want),
        "not the refusal of a missing QUIC ingress: {}",
        s.why
    );
    assert!(run
        .log
        .iter()
        .any(|l| l.starts_with("step quic-task: refused:")));
    assert!(!run.log.iter().any(|l| l == "step scheduler-renewal: ok"));
}

#[test]
fn grant_host_defeat_without_renewal_the_scheduler_is_refused_grant_expired() {
    let name = "grant_host_defeat_without_renewal_the_scheduler_is_refused_grant_expired";
    if !host_ready(name) {
        return;
    }
    // DEFEAT: the scheduler's renewal is turned off after the quic-task step, so its 60 s token lapses.
    // `MELT_REFERENCE_DEFEAT_KEEP_RENEWAL=1` leaves the renewal on, and this case must then fail.
    let keep = std::env::var("MELT_REFERENCE_DEFEAT_KEEP_RENEWAL").as_deref() == Ok("1");
    let (run, result) = run_reference(
        "r",
        Opts {
            renew: keep,
            ..Opts::FULL
        },
    );
    let s = result.expect_err("a scheduler whose token lapsed must be refused");
    assert_eq!(s.step, "scheduler-renewal", "{}\n{:#?}", s.why, run.log);
    assert!(s.why.contains("grant-expired"), "{}", s.why);
}
