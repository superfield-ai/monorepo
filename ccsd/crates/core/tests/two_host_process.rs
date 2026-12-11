//! The M5 process evidence across two hosts (feature
//! `ccsd-m5-two-host-evidence-optional`, owner decision of 11 December 2026,
//! `docs/engineering-strategy.md` section 4, "Optional items built against
//! local real counterparts"). A hand run: it starts Docker containers, which
//! the CI image refuses (no nested containers), so `ci/not-run-in-ci.tsv`
//! names every test here.
//!
//! ```sh
//! cargo test -p ccsd-core --test two_host_process -- --ignored --nocapture --test-threads=1
//! ```
//!
//! HOST TIER: `two-container-local`. fastenv microVMs (tier `two-vm-local`)
//! need firecracker, which this host does not have installed, so the fallback
//! of the owner decision runs: two containers (`debian:stable-slim`), each
//! with its own network namespace, its own address on a private Docker bridge
//! network with no egress, its own mount namespace, its own writable layer and
//! its own bind-mounted 0700 directory (its disk), its own hostname and its
//! own random host identity. ONE KERNEL IS SHARED: the two containers report
//! the same `boot_id`, so a kernel or host root compromise reaches both, and
//! this is not the independent host trust domains L2 asks for
//! (`ccsd/docs/testing-design.md`, "L2"). Every run checks the pair with
//! [`two_host_evidence`] and prints both identities and addresses. The defeat
//! run puts both sides in one network namespace with one identity and the check
//! refuses it.
//!
//! THE NETWORK PATH. ccsd's seal, sink, verifier and checkpoint wires are Unix
//! sockets. Between the hosts each is carried over TCP across the bridge by a
//! relay process on each host (this test binary in relay mode, `relay_entry`).
//! The relay adds no authentication and no TLS. The kernel's peer UID checks
//! (seal service, checkpoint store, verifier) therefore see the relay's UID on
//! the far side, which is the same single UID here: they are not a cross-host
//! check. What authenticates across the hosts is what each wire pins: the seal
//! service key (`--seal-service-key`), the checkpoint signing and publisher
//! keys, and the receipt issuer key.
//!
//! WHERE THINGS RUN. Host B is the operator host: the seal service, the audit
//! sink, the verifier and the checkpoint store, plus shard B. Host A holds
//! shard A, whose every seal, audit and checkpoint call crosses the network.
//! The test process is the trusted controller (the role the hypervisor plays
//! in L2): it starts processes in each container, reads both directories, and
//! speaks to each daemon's socket through its directory. A network partition
//! is `docker network disconnect` of host A, and the repair reconnects it with
//! its own address.
//!
//! ONE UID, as every other M5 process test: the host has one usable account.
//!
//! NOT PROVEN: separate kernels or machines (one kernel is shared), a cut
//! between real switches, TLS or mutual authentication on the network path
//! (none exists in ccsd's wires; the relay is a test transport), a second UID,
//! a hardware seal, a real object-lock sink.

mod support;

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;

use ccsd_core::operator_seal::{load_instance, store_instance, OperatorSeal};
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::receipt::ReceiptIssuer;
use ccsd_protocol::audit_wire::{HEALTH_DENY, HEALTH_OK};
use ccsd_protocol::{read_frame, write_frame, Frame, Message, SecretBytes};

const IMAGE: &str = "debian:stable-slim";
const PW_A: &[u8] = b"SYNTHETIC-2HOST-A-SECRET-4f1c9e07d2";
const PW_B: &[u8] = b"SYNTHETIC-2HOST-B-SECRET-a83b6d51e0";
const ONLY_A: &[u8] = b"SYNTHETIC-2HOST-A-ONLY-PATH-19e7c3";
const ROLE: &str = "/db/app/role";
const ONLY_A_PATH: &str = "/db/only-a";
const IMPORT_VALUE: &str = "SYNTHETIC-2HOST-IMPORT-77ab";
/// The receipt issuer the verifier holds (ADR 0024). Core pins its public key.
const ISSUER_KEY_ID: [u8; 16] = [4; 16];
const ISSUER_SEED: [u8; 32] = [5; 32];
/// The checkpoint store's own signing seed, and core's publisher seed.
const CKPT_SEED: [u8; 32] = [9; 32];
const PUBLISHER_SEED: [u8; 32] = [0x21; 32];
const SEAL_PORT: u16 = 7001;
const SINK_PORT: u16 = 7002;
const VERIFIER_PORT: u16 = 7003;
const CKPT_PORT: u16 = 7004;
const CORE_PORT: u16 = 7101;

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

fn my_gid() -> u32 {
    // SAFETY: getgid cannot fail.
    unsafe { libc::getgid() }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex16(h: &str) -> [u8; 16] {
    let mut id = [0u8; 16];
    for (i, b) in id.iter_mut().enumerate() {
        *b = u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap();
    }
    id
}

fn private(p: &Path) -> PathBuf {
    std::fs::create_dir_all(p).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
    p.to_path_buf()
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    needle.len() <= hay.len() && hay.windows(needle.len()).any(|w| w == needle)
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(files(&p));
            } else if p.is_file() {
                out.push(p);
            }
        }
    }
    out
}

fn wait_for<T>(what: &str, within: Duration, mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + within;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The build directory (`target/<profile>`): every binary the hosts run.
fn profile_dir() -> PathBuf {
    let me = std::env::current_exe().unwrap();
    me.parent().unwrap().parent().unwrap().to_path_buf()
}

fn bin(name: &str) -> String {
    let p = profile_dir().join(name);
    assert!(p.is_file(), "no {name} at {}", p.display());
    p.display().to_string()
}

/// The audit crate's binaries, built once with the defeat feature so the
/// checkpoint store accepts `--test-defeat-head-check` (off unless passed), as
/// `freshness_restore_process.rs` builds them.
fn audit_bins() {
    static BUILD: std::sync::Once = std::sync::Once::new();
    BUILD.call_once(|| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let mut b = Command::new(cargo);
        b.args([
            "build",
            "--offline",
            "-p",
            "ccsd-audit",
            "--features",
            "test-defeat-checkpoint-head",
            "--bin",
            "ccsd-audit-sink",
            "--bin",
            "ccsd-checkpoint-store",
            "--bin",
            "ccsd-audit-verifier",
            "--bin",
            "ccsd-audit-shipper",
        ]);
        if profile_dir().file_name().is_some_and(|n| n == "release") {
            b.arg("--release");
        }
        assert!(b.status().unwrap().success(), "cannot build the audit bins");
    });
}

fn docker(args: &[&str]) -> Output {
    Command::new("docker")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("docker")
}

fn dk(args: &[&str]) -> String {
    let o = docker(args);
    assert!(
        o.status.success(),
        "docker {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn call(socket: &Path, message: Message) -> Option<Message> {
    let mut s = UnixStream::connect(socket).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(30))).ok()?;
    write_frame(
        &mut s,
        &Frame {
            request_id: [3; 16],
            message,
        },
    )
    .ok()?;
    read_frame(&mut s).ok().map(|f| f.message)
}

fn must(socket: &Path, message: Message) -> Message {
    call(socket, message).unwrap_or_else(|| panic!("no answer on {}", socket.display()))
}

// ---- the relay -------------------------------------------------------------

enum Conn {
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl Conn {
    fn try_clone(&self) -> std::io::Result<Conn> {
        Ok(match self {
            Conn::Unix(s) => Conn::Unix(s.try_clone()?),
            Conn::Tcp(s) => Conn::Tcp(s.try_clone()?),
        })
    }
    fn shutdown_write(&self) {
        let _ = match self {
            Conn::Unix(s) => s.shutdown(std::net::Shutdown::Write),
            Conn::Tcp(s) => s.shutdown(std::net::Shutdown::Write),
        };
    }
    fn connect(to: &str) -> std::io::Result<Conn> {
        if let Some(p) = to.strip_prefix("unix:") {
            Ok(Conn::Unix(UnixStream::connect(p)?))
        } else {
            let addr = to.strip_prefix("tcp:").expect("tcp: or unix:");
            let a = addr.parse().expect("an address");
            let s = TcpStream::connect_timeout(&a, Duration::from_secs(5))?;
            s.set_nodelay(true)?;
            Ok(Conn::Tcp(s))
        }
    }
}

impl Read for Conn {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Conn::Unix(s) => s.read(b),
            Conn::Tcp(s) => s.read(b),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        match self {
            Conn::Unix(s) => s.write(b),
            Conn::Tcp(s) => s.write(b),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn pump(mut from: Conn, mut to: Conn) {
    let _ = std::io::copy(&mut from, &mut to);
    to.shutdown_write();
}

fn serve(client: Conn, target: String) {
    std::thread::spawn(move || {
        // A target that does not answer drops the client: it sees the same
        // closed connection a dead peer gives.
        let Ok(up) = Conn::connect(&target) else {
            return;
        };
        let (c2, u2) = (client.try_clone().unwrap(), up.try_clone().unwrap());
        std::thread::spawn(move || pump(c2, u2));
        pump(up, client);
    });
}

/// Relay mode of this test binary, run inside a host by `Host::relay`. With
/// no `C2H_RELAY` it does nothing, so a plain `--ignored` run passes it.
#[test]
#[ignore = "relay mode of the two-host hand run: runs only inside a host container with C2H_RELAY set"]
fn relay_entry() {
    let Ok(spec) = std::env::var("C2H_RELAY") else {
        return;
    };
    let (listen, target) = spec.split_once("->").expect("LISTEN->TARGET");
    let target = target.to_string();
    if let Some(p) = listen.strip_prefix("unix:") {
        let _ = std::fs::remove_file(p);
        let l = UnixListener::bind(p).unwrap();
        println!("relay ready {spec}");
        for c in l.incoming().flatten() {
            serve(Conn::Unix(c), target.clone());
        }
    } else {
        let addr = listen.strip_prefix("tcp:").expect("tcp: or unix:");
        let l = TcpListener::bind(addr).unwrap();
        println!("relay ready {spec}");
        for c in l.incoming().flatten() {
            let _ = c.set_nodelay(true);
            serve(Conn::Tcp(c), target.clone());
        }
    }
}

// ---- hosts -----------------------------------------------------------------

/// What one host says about itself, read inside its container.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Facts {
    container: String,
    hostname: String,
    address: String,
    net_ns: String,
    mnt_ns: String,
    uts_ns: String,
    boot_id: String,
    kernel: String,
    identity: String,
    disk: PathBuf,
}

/// The evidence check: two hosts or not, and at which tier. Refuses a pair
/// that shares a network namespace, an address, a mount namespace, a
/// hostname, a host identity, or a disk one side can see of the other.
fn two_host_evidence(
    a: &Facts,
    b: &Facts,
    a_sees_b_disk: bool,
    b_sees_a_disk: bool,
) -> Result<&'static str, Vec<String>> {
    let mut why = Vec::new();
    let same = |what: &str, x: &str, y: &str, why: &mut Vec<String>| {
        if x == y {
            why.push(format!("one {what} on both sides ({x})"));
        }
    };
    same("network namespace", &a.net_ns, &b.net_ns, &mut why);
    same("network address", &a.address, &b.address, &mut why);
    same("mount namespace", &a.mnt_ns, &b.mnt_ns, &mut why);
    same("hostname", &a.hostname, &b.hostname, &mut why);
    same("host identity", &a.identity, &b.identity, &mut why);
    if a.disk == b.disk {
        why.push(format!("one disk on both sides ({})", a.disk.display()));
    }
    if a_sees_b_disk || b_sees_a_disk {
        why.push("one host can read the other's disk".into());
    }
    if !why.is_empty() {
        return Err(why);
    }
    Ok(if a.boot_id == b.boot_id {
        "two-container-local"
    } else {
        "two-vm-local"
    })
}

/// A process started inside a host with `docker exec -d`.
struct Proc {
    container: String,
    pidfile: PathBuf,
    log: PathBuf,
}

impl Proc {
    fn pid(&self) -> Option<String> {
        std::fs::read_to_string(&self.pidfile)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
    fn alive(&self) -> bool {
        let Some(pid) = self.pid() else {
            return true;
        };
        docker(&[
            "exec",
            &self.container,
            "sh",
            "-c",
            &format!("kill -0 {pid}"),
        ])
        .status
        .success()
    }
    fn signal(&self, sig: &str) {
        let pid = wait_for("a pid file", LISTEN_WAIT, || self.pid());
        let _ = docker(&[
            "exec",
            &self.container,
            "sh",
            "-c",
            &format!("kill {sig} {pid}"),
        ]);
        wait_for("the process to end", Duration::from_secs(60), || {
            (!self.alive()).then_some(())
        });
    }
    fn kill(&self) {
        self.signal("-KILL");
    }
    fn stop(&self) {
        self.signal("-TERM");
    }
    /// Waits for `line` in the log, or the exit of the process.
    fn wait_line(&self, line: &str) -> Result<(), String> {
        let end = Instant::now() + LISTEN_WAIT;
        let mut checked = Instant::now();
        loop {
            if self.log().contains(line) {
                return Ok(());
            }
            if checked.elapsed() > Duration::from_secs(1) {
                checked = Instant::now();
                if !self.alive() {
                    std::thread::sleep(Duration::from_millis(200));
                    return Err(format!("exited: {}", self.log()));
                }
            }
            if Instant::now() > end {
                return Err(format!(
                    "no {line:?} within {LISTEN_WAIT:?}: {}",
                    self.log()
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if let Some(pid) = self.pid() {
            let _ = docker(&[
                "exec",
                &self.container,
                "sh",
                "-c",
                &format!("kill -KILL {pid}"),
            ]);
        }
    }
}

struct Host {
    container: String,
    root: PathBuf,
    ip: String,
    n: AtomicU32,
}

impl Host {
    fn p(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// Starts `argv` in this host. Its stdout and stderr go to a log in this
    /// host's directory, its pid to a pid file there.
    fn spawn(&self, name: &str, argv: &[String], env: &[(&str, &str)]) -> Proc {
        let n = self.n.fetch_add(1, Ordering::SeqCst);
        let pidfile = self.p(&format!("{name}.{n}.pid"));
        let log = self.p(&format!("{name}.{n}.log"));
        let script = format!(
            "echo $$ > '{}'; exec \"$@\" > '{}' 2>&1",
            pidfile.display(),
            log.display()
        );
        let mut args: Vec<String> = vec!["exec".into(), "-d".into()];
        for (k, v) in env {
            args.push("-e".into());
            args.push(format!("{k}={v}"));
        }
        args.extend([
            self.container.clone(),
            "sh".into(),
            "-c".into(),
            script,
            "sh".into(),
        ]);
        args.extend(argv.iter().cloned());
        let a: Vec<&str> = args.iter().map(String::as_str).collect();
        dk(&a);
        Proc {
            container: self.container.clone(),
            pidfile,
            log,
        }
    }

    /// Runs `argv` in this host to its end: (success, stdout and stderr).
    fn run(&self, argv: &[String], stdin: Option<&[u8]>) -> (bool, String) {
        let mut args: Vec<String> = vec!["exec".into()];
        if stdin.is_some() {
            args.push("-i".into());
        }
        args.push(self.container.clone());
        args.extend(argv.iter().cloned());
        let mut c = Command::new("docker")
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = c.stdin.take().unwrap();
        if let Some(b) = stdin {
            input.write_all(b).unwrap();
        }
        drop(input);
        let o = c.wait_with_output().unwrap();
        let mut t = String::from_utf8_lossy(&o.stdout).into_owned();
        t.push_str(&String::from_utf8_lossy(&o.stderr));
        (o.status.success(), t)
    }

    fn sh(&self, script: &str) -> (bool, String) {
        self.run(&["sh".into(), "-c".into(), script.into()], None)
    }

    /// A relay in this host: `LISTEN->TARGET`, each `unix:PATH` or `tcp:ADDR`.
    fn relay(&self, name: &str, spec: &str) -> Proc {
        let exe = std::env::current_exe().unwrap().display().to_string();
        let p = self.spawn(
            name,
            &[
                exe,
                "--exact".into(),
                "relay_entry".into(),
                "--ignored".into(),
                "--nocapture".into(),
                "--test-threads=1".into(),
            ],
            &[("C2H_RELAY", spec)],
        );
        p.wait_line("relay ready")
            .unwrap_or_else(|e| panic!("relay {spec}: {e}"));
        p
    }

    /// Exposes a local Unix socket of this host on `port` of its address.
    fn export(&self, port: u16, socket: &Path) -> Proc {
        self.relay(
            &format!("export-{port}"),
            &format!("tcp:0.0.0.0:{port}->unix:{}", socket.display()),
        )
    }

    /// A local Unix socket of this host that reaches `port` of `far`.
    fn import(&self, socket: &Path, far: &Host, port: u16) -> Proc {
        self.relay(
            &format!("import-{port}"),
            &format!("unix:{}->tcp:{}:{port}", socket.display(), far.ip),
        )
    }

    fn facts(&self) -> Facts {
        let (ok, t) = self.sh(
            "hostname; readlink /proc/self/ns/net; readlink /proc/self/ns/mnt; \
             readlink /proc/self/ns/uts; cat /proc/sys/kernel/random/boot_id; uname -r",
        );
        assert!(ok, "{t}");
        let l: Vec<&str> = t.lines().collect();
        Facts {
            container: self.container.clone(),
            hostname: l[0].into(),
            address: self.ip.clone(),
            net_ns: l[1].into(),
            mnt_ns: l[2].into(),
            uts_ns: l[3].into(),
            boot_id: l[4].into(),
            kernel: l[5].into(),
            identity: std::fs::read_to_string(self.p("host-identity"))
                .unwrap()
                .trim()
                .into(),
            disk: self.root.clone(),
        }
    }

    /// Whether this host can see `path` at all.
    fn sees(&self, path: &Path) -> bool {
        docker(&[
            "exec",
            &self.container,
            "sh",
            "-c",
            &format!("test -e '{}'", path.display()),
        ])
        .status
        .success()
    }

    /// Every file of this host's own view, outside /proc, /sys, /dev and the
    /// read-only build directory, that holds `needle` (a printable secret).
    fn grep_all(&self, needle: &[u8]) -> String {
        let n = String::from_utf8_lossy(needle).into_owned();
        let profile = profile_dir()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let (_, t) = self.run(
            &[
                "grep".into(),
                "-rlsF".into(),
                "--exclude-dir=proc".into(),
                "--exclude-dir=sys".into(),
                "--exclude-dir=dev".into(),
                format!("--exclude-dir={profile}"),
                n,
                "/".into(),
            ],
            None,
        );
        t.trim().to_string()
    }

    /// A network partition: this host leaves the network.
    fn cut(&self, net: &str) {
        dk(&["network", "disconnect", net, &self.container]);
    }

    /// The repair: this host joins again with its own address.
    fn heal(&self, net: &str) {
        dk(&["network", "connect", "--ip", &self.ip, net, &self.container]);
    }
}

/// Two hosts on one private network. Dropping it removes exactly the
/// containers and the network it made.
struct Pair {
    tmp: Option<tempfile::TempDir>,
    net: String,
    a: Host,
    b: Host,
    tier: &'static str,
}

static SUBNET: AtomicU32 = AtomicU32::new(0);

impl Pair {
    fn new(tag: &str) -> Pair {
        match Pair::make(tag, false) {
            Ok(p) => p,
            Err(e) => panic!("not two hosts: {}", e.1.join("; ")),
        }
    }

    /// `one_namespace`: the defeat layout, host B in host A's network
    /// namespace with host A's directory and identity.
    fn make(tag: &str, one_namespace: bool) -> Result<Pair, Box<(Pair, Vec<String>)>> {
        audit_bins();
        let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
        std::fs::create_dir_all(&base).unwrap();
        let tmp = tempfile::Builder::new()
            .prefix(&format!("c2h-{tag}-"))
            .tempdir_in(&base)
            .unwrap();
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        private(&tmp.path().join("ctl"));
        let net = format!("c2h-{tag}-{}", std::process::id());
        // A private subnet of its own, so a host can rejoin with its address.
        let mut subnet = String::new();
        for _ in 0..40 {
            let k = (std::process::id() + SUBNET.fetch_add(1, Ordering::SeqCst) * 7) % 200 + 20;
            subnet = format!("10.231.{k}");
            let o = docker(&[
                "network",
                "create",
                "--internal",
                "--subnet",
                &format!("{subnet}.0/24"),
                &net,
            ]);
            if o.status.success() {
                break;
            }
            subnet.clear();
        }
        assert!(!subnet.is_empty(), "no free private subnet for {net}");
        let profile = profile_dir().display().to_string();
        let user = format!("{}:{}", me(), my_gid());
        let mut hosts = Vec::new();
        for (h, ip) in [("a", 10), ("b", 20)] {
            let container = format!("{net}-{h}");
            let shared = one_namespace && h == "b";
            let root = if shared {
                tmp.path().join("a")
            } else {
                private(&tmp.path().join(h))
            };
            let vol = format!("{}:{}", root.display(), root.display());
            let bins = format!("{profile}:{profile}:ro");
            let ipaddr = format!("{subnet}.{ip}");
            let hostname = format!("host-{h}");
            let netopt = format!("container:{net}-a");
            let mut args = vec!["run", "-d", "--init", "--name", &container, "--user", &user];
            if shared {
                args.extend(["--network", &netopt]);
            } else {
                args.extend(["--network", &net, "--ip", &ipaddr, "--hostname", &hostname]);
            }
            args.extend(["-v", &vol, "-v", &bins, IMAGE, "sleep", "infinity"]);
            dk(&args);
            let host = Host {
                container,
                root,
                ip: if shared {
                    format!("{subnet}.10")
                } else {
                    ipaddr
                },
                n: AtomicU32::new(0),
            };
            if !shared {
                // The host's own identity, made inside it.
                let (ok, t) = host.sh(&format!(
                    "head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \\n' > '{}'",
                    host.p("host-identity").display()
                ));
                assert!(ok, "{t}");
            }
            hosts.push(host);
        }
        let b = hosts.pop().unwrap();
        let a = hosts.pop().unwrap();
        let mut pair = Pair {
            tmp: Some(tmp),
            net,
            a,
            b,
            tier: "",
        };
        let (fa, fb) = (pair.a.facts(), pair.b.facts());
        let (ab, ba) = (pair.a.sees(&pair.b.root), pair.b.sees(&pair.a.root));
        let ab = ab && pair.a.root != pair.b.root;
        let ba = ba && pair.a.root != pair.b.root;
        for f in [&fa, &fb] {
            println!(
                "host {} hostname {} address {} identity {} net {} mnt {} uts {} boot_id {} kernel {} disk {}",
                f.container, f.hostname, f.address, f.identity, f.net_ns, f.mnt_ns, f.uts_ns,
                f.boot_id, f.kernel, f.disk.display()
            );
        }
        match two_host_evidence(&fa, &fb, ab, ba) {
            Ok(tier) => {
                pair.tier = tier;
                println!("two-host evidence check: ACCEPTED, tier {tier}");
                if fa.boot_id == fb.boot_id {
                    println!(
                        "one kernel is shared (boot_id {}): not separate machines",
                        fa.boot_id
                    );
                }
                Ok(pair)
            }
            Err(why) => {
                println!("two-host evidence check: REFUSED: {}", why.join("; "));
                Err(Box::new((pair, why)))
            }
        }
    }

    fn root(&self) -> &Path {
        self.tmp.as_ref().unwrap().path()
    }

    fn ctl(&self, name: &str) -> PathBuf {
        self.root().join("ctl").join(name)
    }
}

impl Drop for Pair {
    fn drop(&mut self) {
        for c in [&self.b.container, &self.a.container] {
            let _ = docker(&["rm", "-f", c]);
        }
        let _ = docker(&["network", "rm", &self.net]);
        // Sinks leave read-only files behind.
        let _ = Command::new("chmod")
            .args(["-R", "u+rwx"])
            .arg(self.root())
            .status();
        if std::env::var_os("C2H_KEEP").is_some() {
            let kept = self.tmp.take().unwrap().keep();
            println!("kept {}", kept.display());
        }
    }
}

// ---- the operator host's services -----------------------------------------

/// The seal service in host B, exported on [`SEAL_PORT`]. Returns the process,
/// its pinned public key and its socket.
fn seal_service(b: &Host, name: &str) -> (Proc, String, PathBuf) {
    let dir = private(&b.p("seal"));
    let sock = b.p("seal.sock");
    let _ = std::fs::remove_file(&sock);
    let p = b.spawn(
        name,
        &[
            bin("ccsd-seal-service"),
            "--dir".into(),
            dir.display().to_string(),
            "--socket".into(),
            sock.display().to_string(),
        ],
        &[],
    );
    p.wait_line("public key ")
        .unwrap_or_else(|e| panic!("seal service: {e}"));
    wait_for("the seal socket", LISTEN_WAIT, || {
        sock.exists().then_some(())
    });
    let key = p
        .log()
        .lines()
        .find_map(|l| l.split("public key ").nth(1))
        .unwrap()
        .trim()
        .to_string();
    (p, key, sock)
}

fn sink(b: &Host) -> (Proc, PathBuf) {
    let dir = private(&b.p("sink"));
    let sock = b.p("s.sock");
    let p = b.spawn(
        "sink",
        &[
            bin("ccsd-audit-sink"),
            "--dir".into(),
            dir.display().to_string(),
            "--socket".into(),
            sock.display().to_string(),
        ],
        &[],
    );
    p.wait_line("ready").unwrap_or_else(|e| panic!("sink: {e}"));
    (p, sock)
}

fn publisher_key_hex() -> String {
    hex(
        &ccsd_core::checkpoint::CheckpointSigner::from_seed(&PUBLISHER_SEED)
            .unwrap()
            .public_key(),
    )
}

fn write_secret_file(path: &Path, bytes: &[u8]) {
    std::fs::write(path, hex(bytes)).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

/// The checkpoint store in host B for `store`: process, signing key, socket.
fn checkpoint_store(b: &Host, store: [u8; 16], defeat: bool) -> (Proc, String, PathBuf) {
    let head = private(&b.p("head"));
    let seed = head.join("seed");
    if !seed.exists() {
        write_secret_file(&seed, &CKPT_SEED);
    }
    let sock = b.p("k.sock");
    let _ = std::fs::remove_file(&sock);
    let mut argv = vec![
        bin("ccsd-checkpoint-store"),
        "--sink".into(),
        b.p("s.sock").display().to_string(),
        "--head-dir".into(),
        head.join("live").display().to_string(),
        "--seed-file".into(),
        seed.display().to_string(),
        "--socket".into(),
        sock.display().to_string(),
        "--hardened".into(),
        "--core-uid".into(),
        me().to_string(),
        "--publisher-key".into(),
        publisher_key_hex(),
        "--store-id".into(),
        hex(&store),
    ];
    if defeat {
        argv.extend(["--test-defeat-head-check".into(), "1".into()]);
    }
    let p = b.spawn("ckpt", &argv, &[]);
    p.wait_line("ready")
        .unwrap_or_else(|e| panic!("checkpoint store: {e}"));
    let key = p
        .log()
        .lines()
        .find_map(|l| l.strip_prefix("key "))
        .unwrap()
        .trim()
        .to_string();
    (p, key, sock)
}

fn checkpoint_count(b: &Host) -> usize {
    std::fs::read_dir(b.p("sink"))
        .unwrap()
        .map(|d| std::fs::read_dir(d.unwrap().path()).unwrap().count())
        .sum()
}

// ---- shards ----------------------------------------------------------------

fn policy(store: [u8; 16]) -> Vec<u8> {
    Policy {
        store_id: store,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![Rule {
            id: "release".into(),
            kind: RuleKind::Allow,
            selectors: Selectors {
                actions: BTreeSet::from([Action::Release]),
                uids: BTreeSet::from([me()]),
                paths: BTreeSet::from(["/db/**".to_string()]),
                tiers: BTreeSet::from([0, 1]),
            },
            constraints: Constraints {
                delivery_modes: Some(BTreeSet::from([DeliveryMode::SocketRelease])),
                ..Default::default()
            },
        }],
        sources: Default::default(),
    }
    .encode()
}

fn release(socket: &Path, path: &str) -> Option<Message> {
    call(socket, Message::SecretRelease { path: path.into() })
}

fn released(m: &Option<Message>, v: &[u8]) -> bool {
    matches!(m, Some(Message::SecretReleased { secret, .. }) if secret.expose() == v)
}

fn store_secret(socket: &Path, path: &str, v: &[u8]) {
    assert!(matches!(
        must(
            socket,
            Message::SecretStore {
                owner_uid: me(),
                path: path.into(),
                secret: SecretBytes::new(v.to_vec()),
            }
        ),
        Message::VaultVersion { .. }
    ));
}

/// One `ccsd` daemon in a host.
struct Daemon {
    proc: Proc,
    sock: PathBuf,
}

/// The common daemon flags; `extra` adds the store choice and the wires.
fn daemon_argv(sock: &Path, store: &Path, extra: &[String]) -> Vec<String> {
    let uid = me().to_string();
    let mut v = vec![
        bin("ccsd"),
        "--socket".into(),
        sock.display().to_string(),
        "--allow-uid".into(),
        uid.clone(),
        "--admin".into(),
        uid.clone(),
        "--responder".into(),
        uid,
        "--store".into(),
        store.display().to_string(),
    ];
    v.extend(extra.iter().cloned());
    v
}

fn start_daemon(
    h: &Host,
    name: &str,
    sock: &Path,
    store: &Path,
    extra: &[String],
) -> Result<Daemon, String> {
    let _ = std::fs::remove_file(sock);
    let proc = h.spawn(name, &daemon_argv(sock, store, extra), &[]);
    proc.wait_line("listening on")?;
    Ok(Daemon {
        proc,
        sock: sock.to_path_buf(),
    })
}

fn seal_flags(sock: &Path, key: &str) -> Vec<String> {
    vec![
        "--seal-service".into(),
        sock.display().to_string(),
        "--seal-service-key".into(),
        key.into(),
    ]
}

fn store_id_of(d: &Daemon) -> [u8; 16] {
    let log = d.proc.log();
    let line = log
        .lines()
        .find(|l| l.contains("created store"))
        .unwrap_or_else(|| panic!("no created store line: {log}"));
    unhex16(line.rsplit(' ').next().unwrap())
}

/// A new shard in host `h` on the seal service reached at `seal_sock`: store
/// created, policy applied, vault initialized and `secret` stored at [`ROLE`].
fn new_shard(h: &Host, seal_sock: &Path, key: &str, secret: &[u8]) -> (Daemon, [u8; 16]) {
    let d = start_daemon(
        h,
        "ccsd",
        &h.p("core.sock"),
        &h.p("store"),
        &[
            vec!["--create-store".to_string()],
            seal_flags(seal_sock, key),
        ]
        .concat(),
    )
    .unwrap_or_else(|e| panic!("shard on {}: {e}", h.container));
    let id = store_id_of(&d);
    assert!(matches!(
        must(&d.sock, Message::PolicyApply { policy: policy(id) }),
        Message::PolicyApplied { .. }
    ));
    assert_eq!(must(&d.sock, Message::VaultInit), Message::ControlOk);
    store_secret(&d.sock, ROLE, secret);
    (d, id)
}

/// No secret on any file of either host's directory but inside a sealed vault
/// file, and none in any log.
fn no_secret_leaked(p: &Pair, said: &[String]) {
    let secrets: [&[u8]; 4] = [PW_A, PW_B, ONLY_A, IMPORT_VALUE.as_bytes()];
    for s in said {
        for x in secrets {
            assert!(!contains(s.as_bytes(), x), "secret in output: {s}");
        }
    }
    for f in files(p.root()) {
        let b = std::fs::read(&f).unwrap_or_default();
        for x in secrets {
            assert!(!contains(&b, x), "secret in {}", f.display());
        }
    }
}

// ---- C1: shard access and enrollment --------------------------------------

#[test]
#[ignore = "two-host hand run: starts Docker containers (no nested containers in CI)"]
fn two_hosts_shard_access_enrollment_and_containment() {
    let p = Pair::new("access");
    let (svc, key, svc_sock) = seal_service(&p.b, "seal");
    let _exp = p.b.export(SEAL_PORT, &svc_sock);
    let a_seal = p.a.p("seal.sock");
    let _imp = p.a.import(&a_seal, &p.b, SEAL_PORT);
    println!(
        "tier {}: shard A in {} reaches the seal service in {} at {}:{SEAL_PORT}",
        p.tier, p.a.container, p.b.container, p.b.ip
    );

    let (da, id_a) = new_shard(&p.a, &a_seal, &key, PW_A);
    let (db, id_b) = new_shard(&p.b, &svc_sock, &key, PW_B);
    store_secret(&da.sock, ONLY_A_PATH, ONLY_A);
    assert_ne!(id_a, id_b);
    // D-01: both serve their own value, across the network for A.
    assert!(released(&release(&da.sock, ROLE), PW_A));
    assert!(released(&release(&db.sock, ROLE), PW_B));
    // Enrollment: two instance identities, one per host, at one service.
    let (inst_a, inst_b) = (
        load_instance(&p.a.p("store"), false).unwrap(),
        load_instance(&p.b.p("store"), false).unwrap(),
    );
    assert_ne!(inst_a, inst_b);
    println!(
        "enrolled: host A store {} instance {}, host B store {} instance {}",
        hex(&id_a),
        hex(&inst_a),
        hex(&id_b),
        hex(&inst_b)
    );
    // D-01 cross-shard: A's path and A's policy are refused on B.
    let m = release(&db.sock, ONLY_A_PATH);
    assert!(matches!(m, Some(Message::RuntimeRefused { .. })), "{m:?}");
    let m = must(
        &db.sock,
        Message::PolicyApply {
            policy: policy(id_a),
        },
    );
    assert!(matches!(m, Message::RuntimeRefused { .. }), "{m:?}");

    // D-02 at this tier: host A holds no KEK and no plaintext, and cannot see
    // host B's disk; host B's view holds no plaintext of A.
    let kek = std::fs::read(p.b.p("seal/software.kek")).unwrap();
    assert_eq!(kek.len(), 48);
    for f in files(&p.a.root) {
        let b = std::fs::read(&f).unwrap_or_default();
        assert!(
            !contains(&b, &kek[16..]),
            "the service KEK is on host A: {}",
            f.display()
        );
    }
    assert!(!p.a.sees(&p.b.root), "host A sees host B's disk");
    assert!(!p.b.sees(&p.a.root), "host B sees host A's disk");
    let (_, kek_files) = p.a.sh("find / -xdev -name 'software.kek*' 2>/dev/null");
    assert!(
        kek_files.trim().is_empty(),
        "a KEK file on host A: {kek_files}"
    );
    // The scan finds what is there: a marker planted on host A's disk.
    std::fs::write(p.a.p("marker"), "SYNTHETIC-2HOST-SCAN-MARKER").unwrap();
    assert!(
        p.a.grep_all(b"SYNTHETIC-2HOST-SCAN-MARKER")
            .contains("marker"),
        "the scan of host A finds nothing at all"
    );
    std::fs::remove_file(p.a.p("marker")).unwrap();
    for (h, x) in [
        (&p.a, PW_A),
        (&p.a, PW_B),
        (&p.a, ONLY_A),
        (&p.b, PW_A),
        (&p.b, PW_B),
    ] {
        let hits = h.grep_all(x);
        assert!(hits.is_empty(), "plaintext on {}: {hits}", h.container);
    }
    println!("containment: no KEK and no plaintext in host A's view; neither host sees the other's disk; one kernel shared, so host root is not contained");

    // D-04 across hosts: host A's volume cloned onto host B under a new
    // instance identity does not unseal A's secret.
    let clone = private(&p.b.p("clone"));
    for f in files(&p.a.p("store")) {
        let to = clone.join(f.strip_prefix(p.a.p("store")).unwrap());
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(&f, &to).unwrap();
    }
    std::fs::remove_file(clone.join("seal-instance")).unwrap();
    store_instance(&clone, [9; 16]).unwrap();
    let mut said = vec![];
    match start_daemon(
        &p.b,
        "clone",
        &p.b.p("clone.sock"),
        &clone,
        &[
            vec!["--store-id".to_string(), hex(&id_a)],
            seal_flags(&svc_sock, &key),
        ]
        .concat(),
    ) {
        Err(e) => {
            println!("clone on host B refused at start");
            said.push(e);
        }
        Ok(c) => {
            let _ = call(&c.sock, Message::ConfirmReconcile);
            let m = release(&c.sock, ROLE);
            assert!(!released(&m, PW_A), "the clone unsealed A's secret: {m:?}");
            println!("clone on host B started and was refused a release: {m:?}");
            said.push(format!("{m:?}"));
            said.push(c.proc.log());
        }
    }
    // A and B still serve.
    assert!(released(&release(&da.sock, ROLE), PW_A));
    assert!(released(&release(&db.sock, ROLE), PW_B));
    said.extend([da.proc.log(), db.proc.log(), svc.log()]);
    no_secret_leaked(&p, &said);
    println!("PASS two_hosts_shard_access_enrollment_and_containment");
}

// ---- C1: recovery ----------------------------------------------------------

#[test]
#[ignore = "two-host hand run: starts Docker containers (no nested containers in CI)"]
fn two_hosts_recovery_after_a_partition_and_a_lost_seal_service() {
    let p = Pair::new("recover");
    let (svc, key, svc_sock) = seal_service(&p.b, "seal");
    let _exp = p.b.export(SEAL_PORT, &svc_sock);
    let a_seal = p.a.p("seal.sock");
    let _imp = p.a.import(&a_seal, &p.b, SEAL_PORT);
    let (da, id_a) = new_shard(&p.a, &a_seal, &key, PW_A);
    let (db, _) = new_shard(&p.b, &svc_sock, &key, PW_B);
    let inst_a = load_instance(&p.a.p("store"), false).unwrap();
    let flags = [
        vec!["--store-id".to_string(), hex(&id_a)],
        seal_flags(&a_seal, &key),
    ]
    .concat();
    let mut said = vec![];

    // A partition: host A loses the network and its daemon dies. It does not
    // start without the seal service, though no other key exists on host A.
    da.proc.kill();
    p.a.cut(&p.net);
    let e = start_daemon(&p.a, "ccsd", &da.sock, &p.a.p("store"), &flags)
        .err()
        .expect("shard A started with no route to its seal service");
    println!(
        "partitioned host A: shard A refused to start: {}",
        e.lines().last().unwrap_or("")
    );
    said.push(e);
    // Host B is untouched and serves.
    assert!(released(&release(&db.sock, ROLE), PW_B));
    p.a.heal(&p.net);
    let da = start_daemon(&p.a, "ccsd", &da.sock, &p.a.p("store"), &flags)
        .unwrap_or_else(|e| panic!("shard A after the repair: {e}"));
    let _ = call(&da.sock, Message::ConfirmReconcile);
    assert!(released(&release(&da.sock, ROLE), PW_A));
    println!("repaired: shard A starts again and serves over the network");

    // The seal service is lost on host B: shard A refuses to start, then
    // returns with its enrollment intact when the service does.
    da.proc.stop();
    svc.kill();
    let e = start_daemon(&p.a, "ccsd", &da.sock, &p.a.p("store"), &flags)
        .err()
        .expect("shard A started with its seal service down");
    println!("seal service down on host B: shard A refused to start");
    said.push(e);
    let (svc2, key2, _) = seal_service(&p.b, "seal-again");
    assert_eq!(key2, key, "the service came back with another key");
    let da = start_daemon(&p.a, "ccsd", &da.sock, &p.a.p("store"), &flags)
        .unwrap_or_else(|e| panic!("shard A after the service returned: {e}"));
    let _ = call(&da.sock, Message::ConfirmReconcile);
    assert!(released(&release(&da.sock, ROLE), PW_A));
    assert_eq!(load_instance(&p.a.p("store"), false).unwrap(), inst_a);
    // Shard B reopens on the returned service too.
    db.proc.stop();
    let id_b = store_id_of(&db);
    let db = start_daemon(
        &p.b,
        "ccsd",
        &db.sock,
        &p.b.p("store"),
        &[
            vec!["--store-id".to_string(), hex(&id_b)],
            seal_flags(&svc_sock, &key),
        ]
        .concat(),
    )
    .unwrap();
    assert!(released(&release(&db.sock, ROLE), PW_B));
    println!("recovered: the service returned with the same key and shard A's enrollment intact");
    said.extend([da.proc.log(), db.proc.log(), svc2.log()]);
    no_secret_leaked(&p, &said);
    println!("PASS two_hosts_recovery_after_a_partition_and_a_lost_seal_service");
}

// ---- C2: sink failure ------------------------------------------------------

#[test]
#[ignore = "two-host hand run: starts Docker containers (no nested containers in CI)"]
fn two_hosts_a_partitioned_sink_denies_grants_after_the_deadline_and_a_receipt_lifts_it() {
    let p = Pair::new("sink");
    // Host B: sink and verifier, exported. Host A: core and its shipper.
    let (_sink, sink_sock) = sink(&p.b);
    let ver_dir = private(&p.b.p("ver"));
    write_secret_file(&ver_dir.join("seed"), &ISSUER_SEED);
    let core_on_b = p.b.p("core-a.sock");
    let ver_sock = p.b.p("v.sock");
    let a_core = p.a.p("core.sock");
    let _x1 = p.b.export(SINK_PORT, &sink_sock);
    let _x2 = p.b.export(VERIFIER_PORT, &ver_sock);
    let _x3 = p.a.export(CORE_PORT, &a_core);
    let _i1 = p.b.import(&core_on_b, &p.a, CORE_PORT);
    let a_sink = p.a.p("s.sock");
    let a_ver = p.a.p("v.sock");
    let _i2 = p.a.import(&a_sink, &p.b, SINK_PORT);
    let _i3 = p.a.import(&a_ver, &p.b, VERIFIER_PORT);
    let ver = p.b.spawn(
        "verifier",
        &[
            bin("ccsd-audit-verifier"),
            "--serve".into(),
            ver_sock.display().to_string(),
            "--sink".into(),
            sink_sock.display().to_string(),
            "--seed-file".into(),
            ver_dir.join("seed").display().to_string(),
            "--key-id".into(),
            hex(&ISSUER_KEY_ID),
            "--core-socket".into(),
            core_on_b.display().to_string(),
            "--core-uid".into(),
            me().to_string(),
        ],
        &[],
    );
    ver.wait_line("ready")
        .unwrap_or_else(|e| panic!("verifier: {e}"));
    let prog = p.a.p("ship.sh");
    std::fs::write(
        &prog,
        format!("#!/bin/sh\nexec {} \"$@\"\n", bin("ccsd-audit-shipper")),
    )
    .unwrap();
    std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o700)).unwrap();
    let spec = p.a.p("ship.json");
    std::fs::write(
        &spec,
        format!(
            r#"{{"uid":{},"verifier_uid":{},"sink_socket":"{}","verifier_socket":"{}","poll_ms":100}}"#,
            me(),
            me(),
            a_sink.display(),
            a_ver.display()
        ),
    )
    .unwrap();
    let issuer = ReceiptIssuer::from_seed(&ISSUER_SEED, ISSUER_KEY_ID).unwrap();
    let d = start_daemon(
        &p.a,
        "ccsd",
        &a_core,
        &p.a.p("store"),
        &[
            "--create-store".into(),
            "--audit-shipper".into(),
            spec.display().to_string(),
            "--audit-shipper-bin".into(),
            prog.display().to_string(),
            "--receipt-issuer-key".into(),
            format!("{}:{}", hex(&ISSUER_KEY_ID), hex(&issuer.public_key())),
        ],
    )
    .unwrap_or_else(|e| panic!("core on host A: {e}"));
    let prepare = || -> u16 {
        match must(
            &d.sock,
            Message::SessionPrepare {
                service_id: [1; 16],
                incarnation_id: [2; 16],
                nonce: [3; 16],
                digest: [4; 32],
                job_deadline: None,
                path: "/app/db".into(),
                tier: 1,
                assurance: 0,
                local_lifetime_secs: 60,
                upstream_lifetime_secs: None,
                scopes: vec!["connect".into()],
                destination: None,
                delivery_mode: 0,
            },
        ) {
            Message::RuntimeRefused { code, .. } => code,
            other => panic!("prepare: {other:?}"),
        }
    };
    let status = || -> (u64, u64, u8) {
        match must(&d.sock, Message::AuditStatusRequest) {
            Message::AuditStatus { status } => (status.acknowledged, status.head, status.health),
            other => panic!("status: {other:?}"),
        }
    };
    // Records made on host A reach the sink on host B, the verifier there
    // signs, and the receipt crosses back: acknowledged reaches the head.
    for _ in 0..3 {
        assert_eq!(prepare(), 3, "no policy: NoPolicy, one audit record");
    }
    let (ack, head) = wait_for(
        "acknowledged == head across the hosts",
        Duration::from_secs(90),
        || {
            let (a, h, _) = status();
            (h >= 3 && a == h).then_some((a, h))
        },
    );
    println!("across the network: acknowledged {ack} of head {head}, receipts from host B");
    let retained = files(&p.b.p("sink")).len();
    assert!(retained > 0, "the sink on host B retained nothing");

    // The partition: host A leaves the network. No receipt can arrive.
    p.a.cut(&p.net);
    let cut = Instant::now();
    assert_eq!(prepare(), 3, "still granted before the deadline");
    wait_for("the denial", Duration::from_secs(150), || {
        (status().2 == HEALTH_DENY).then_some(())
    });
    let waited = cut.elapsed();
    // The 60 s deadline runs from the oldest record with no receipt, which
    // can be a record made just before the cut (a status or prepare whose
    // receipt was still in flight), so the bound from the cut keeps 5 s of
    // room. A denial well before 60 s would still fail here.
    assert!(
        waited >= Duration::from_secs(55),
        "denied after only {waited:?}"
    );
    assert_eq!(
        prepare(),
        22,
        "a grant after the deadline is refused AuditDeadline"
    );
    println!("partitioned host A: grants denied with code 22 after {waited:?} without a receipt");
    // The repair: the backlog ships to host B and a valid receipt lifts it.
    p.a.heal(&p.net);
    wait_for(
        "the receipt after the repair",
        Duration::from_secs(150),
        || {
            let (a, h, health) = status();
            (a == h && health == HEALTH_OK).then_some(())
        },
    );
    assert_eq!(prepare(), 3, "granting resumes after a valid receipt");
    println!("repaired: the backlog reached host B's sink and a receipt lifted the denial");
    no_secret_leaked(&p, &[d.proc.log(), ver.log()]);
    println!(
        "PASS two_hosts_a_partitioned_sink_denies_grants_after_the_deadline_and_a_receipt_lifts_it"
    );
}

// ---- C2: key rotation failure ---------------------------------------------

fn svc_ctl(b: &Host, sock: &Path, verb: &str) -> (bool, String) {
    b.run(
        &[
            bin("ccsd-ctl"),
            "seal-service".into(),
            sock.display().to_string(),
            verb.into(),
        ],
        None,
    )
}

fn rotate_kek(h: &Host, core: &Path) -> (bool, String) {
    h.run(
        &[
            bin("ccsd-ctl"),
            "--socket".into(),
            core.display().to_string(),
            "seal".into(),
            "rotate-kek".into(),
        ],
        None,
    )
}

#[test]
#[ignore = "two-host hand run: starts Docker containers (no nested containers in CI)"]
fn two_hosts_the_service_kek_rotation_waits_for_a_partitioned_shard() {
    let p = Pair::new("rotate");
    let (svc, key, svc_sock) = seal_service(&p.b, "seal");
    let _exp = p.b.export(SEAL_PORT, &svc_sock);
    let a_seal = p.a.p("seal.sock");
    let _imp = p.a.import(&a_seal, &p.b, SEAL_PORT);
    let (da, _) = new_shard(&p.a, &a_seal, &key, PW_A);
    let (db, _) = new_shard(&p.b, &svc_sock, &key, PW_B);
    let kek_before = std::fs::read(p.b.p("seal/software.kek")).unwrap();

    let (ok, t) = svc_ctl(&p.b, &svc_sock, "stage");
    assert!(ok, "stage: {t}");
    // Shard B rewraps. Shard A is cut off and cannot.
    let (ok, t) = rotate_kek(&p.b, &db.sock);
    assert!(ok, "B rotate: {t}");
    p.a.cut(&p.net);
    let (ok, t) = rotate_kek(&p.a, &da.sock);
    assert!(!ok, "A rewrapped with no route to the service: {t}");
    println!(
        "partitioned host A: rotate-kek failed: {}",
        t.lines().last().unwrap_or("")
    );
    // The promote waits for A: it is refused, and nothing moved.
    let (ok, t) = svc_ctl(&p.b, &svc_sock, "promote");
    assert!(!ok, "the promote went ahead without shard A: {t}");
    println!(
        "promote refused while shard A has not rewrapped: {}",
        t.lines().last().unwrap_or("")
    );
    assert_eq!(
        std::fs::read(p.b.p("seal/software.kek")).unwrap(),
        kek_before
    );
    assert!(released(&release(&db.sock, ROLE), PW_B));
    // The repair: A rewraps over the network, the promote and erase proceed.
    p.a.heal(&p.net);
    let (ok, t) = rotate_kek(&p.a, &da.sock);
    assert!(ok, "A rotate after the repair: {t}");
    let (ok, t) = svc_ctl(&p.b, &svc_sock, "promote");
    assert!(ok, "promote: {t}");
    let (ok, t) = svc_ctl(&p.b, &svc_sock, "erase-retired");
    assert!(ok, "erase-retired: {t}");
    assert_ne!(
        std::fs::read(p.b.p("seal/software.kek")).unwrap(),
        kek_before
    );
    assert!(released(&release(&da.sock, ROLE), PW_A));
    assert!(released(&release(&db.sock, ROLE), PW_B));
    // Both reopen under the new KEK after a restart.
    let id_a = store_id_of(&da);
    let id_b = store_id_of(&db);
    da.proc.stop();
    db.proc.stop();
    let da = start_daemon(
        &p.a,
        "ccsd",
        &da.sock,
        &p.a.p("store"),
        &[
            vec!["--store-id".to_string(), hex(&id_a)],
            seal_flags(&a_seal, &key),
        ]
        .concat(),
    )
    .unwrap();
    let db = start_daemon(
        &p.b,
        "ccsd",
        &db.sock,
        &p.b.p("store"),
        &[
            vec!["--store-id".to_string(), hex(&id_b)],
            seal_flags(&svc_sock, &key),
        ]
        .concat(),
    )
    .unwrap();
    assert!(released(&release(&da.sock, ROLE), PW_A));
    assert!(released(&release(&db.sock, ROLE), PW_B));
    println!("repaired: shard A rewrapped over the network, the KEK promoted, both shards reopen");
    no_secret_leaked(&p, &[da.proc.log(), db.proc.log(), svc.log()]);
    println!("PASS two_hosts_the_service_kek_rotation_waits_for_a_partitioned_shard");
}

// ---- C2: identity failure --------------------------------------------------

fn restore_argv(backup: &Path, target: &Path, id: [u8; 16], extra: &[String]) -> Vec<String> {
    let mut v = vec![
        bin("ccsd-ctl"),
        "restore".into(),
        "--backup".into(),
        backup.display().to_string(),
        "--store".into(),
        target.display().to_string(),
        "--store-id".into(),
        hex(&id),
        "--development-unfenced".into(),
    ];
    v.extend(extra.iter().cloned());
    v
}

/// Copies `from` (a file on one host's disk or the controller's) to `to`.
fn transfer(from: &Path, to: &Path) {
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    std::fs::copy(from, to).unwrap();
}

#[test]
#[ignore = "two-host hand run: starts Docker containers (no nested containers in CI)"]
fn two_hosts_a_replaced_host_takes_a_new_identity_and_the_old_one_is_refused() {
    let p = Pair::new("identity");
    let (svc, key, svc_sock) = seal_service(&p.b, "seal");
    let _exp = p.b.export(SEAL_PORT, &svc_sock);
    let a_seal = p.a.p("seal.sock");
    let _imp = p.a.import(&a_seal, &p.b, SEAL_PORT);
    let (da, id_a) = new_shard(&p.a, &a_seal, &key, PW_A);
    let (db, _) = new_shard(&p.b, &svc_sock, &key, PW_B);
    let old = load_instance(&p.a.p("store"), false).unwrap();
    let svc_kek = std::fs::read(p.b.p("seal/software.kek")).unwrap();

    // Host A is lost. Its last vault backup goes to host B, which restores it
    // into incarnation 2 under a new identity at the same service.
    da.proc.stop();
    let backup = p.ctl("a.vault");
    transfer(&p.a.p("store/vault.db"), &backup);
    let on_b = p.b.p("backups/a.vault");
    private(&p.b.p("backups"));
    transfer(&backup, &on_b);
    let target = private(&p.b.p("restored"));
    let (ok, t) = p.b.run(
        &restore_argv(
            &on_b,
            &target,
            id_a,
            &[
                "--checkpoint-socket".into(),
                p.b.p("no-checkpoint.sock").display().to_string(),
                // No checkpoint store runs here: the development reset says
                // freshness is unproven. The key is any valid one.
                "--checkpoint-key".into(),
                publisher_key_hex(),
                "--development-reset".into(),
                "--seal-socket".into(),
                svc_sock.display().to_string(),
                "--prior-seal-instance".into(),
                hex(&old),
            ],
        ),
        None,
    );
    assert!(ok, "restore on host B: {t}");
    assert!(t.contains("restored incarnation 1 -> 2"), "{t}");
    let new = load_instance(&target, false).unwrap();
    assert_ne!(new, old, "the replaced host kept the old identity");
    println!(
        "host B restored shard A into incarnation 2: old identity {} new identity {}",
        hex(&old),
        hex(&new)
    );

    // The operator revokes the old identity at the service on host B.
    OperatorSeal::connect_unix(&svc_sock, old, me())
        .unwrap()
        .revoke()
        .unwrap();
    let rival = OperatorSeal::connect_unix(&svc_sock, old, me()).and_then(|s| s.register(id_a, 2));
    assert!(rival.is_err(), "the revoked identity enrolled again");
    // Host A comes back with its old store: it is refused over the network.
    let flags = [
        vec!["--store-id".to_string(), hex(&id_a)],
        seal_flags(&a_seal, &key),
    ]
    .concat();
    let e = start_daemon(&p.a, "ccsd-old", &da.sock, &p.a.p("store"), &flags)
        .err()
        .expect("the old identity's store started on host A");
    println!("returned host A with the revoked identity: refused to start");
    // The new identity serves the secret on host B.
    let dn = start_daemon(
        &p.b,
        "ccsd-restored",
        &p.b.p("restored.sock"),
        &target,
        &[
            vec!["--store-id".to_string(), hex(&id_a)],
            seal_flags(&svc_sock, &key),
        ]
        .concat(),
    )
    .unwrap_or_else(|e| panic!("the restored store on host B: {e}"));
    let _ = call(&dn.sock, Message::ConfirmReconcile);
    assert!(matches!(
        must(
            &dn.sock,
            Message::PolicyApply {
                policy: policy(id_a)
            }
        ),
        Message::PolicyApplied { .. }
    ));
    assert!(released(&release(&dn.sock, ROLE), PW_A));
    // Only A's identity changed: the service KEK and shard B did not.
    assert_eq!(std::fs::read(p.b.p("seal/software.kek")).unwrap(), svc_kek);
    assert!(released(&release(&db.sock, ROLE), PW_B));
    println!(
        "the new identity on host B serves shard A's secret; shard B and the service KEK unchanged"
    );
    no_secret_leaked(&p, &[t, e, dn.proc.log(), db.proc.log(), svc.log()]);
    println!("PASS two_hosts_a_replaced_host_takes_a_new_identity_and_the_old_one_is_refused");
}

// ---- C2: external freshness restore ---------------------------------------

struct Fresh {
    stale_refused: bool,
    stale_text: String,
}

fn import(h: &Host, core: &Path, path: &str) {
    let (ok, t) = h.run(
        &[
            bin("ccsd-ctl"),
            "--socket".into(),
            core.display().to_string(),
            "vault".into(),
            "import".into(),
            "--path".into(),
            path.into(),
            "--owner-uid".into(),
            me().to_string(),
            "--tier".into(),
            "1".into(),
            "--provider".into(),
            "prov-a".into(),
        ],
        Some(format!("{IMPORT_VALUE}\n").as_bytes()),
    );
    assert!(ok, "import {path}: {t}");
}

/// Shard A on host A publishes a checkpoint per commit to the store on host
/// B. Backups of host A restore on host B. `defeat` restarts the checkpoint
/// store with its head check off before the stale snapshot restore.
fn freshness(defeat: bool) -> Fresh {
    let p = Pair::new(if defeat { "freshd" } else { "fresh" });
    let (_sink, _) = sink(&p.b);
    // The store, created on host A with its software KEK.
    let d = start_daemon(
        &p.a,
        "ccsd",
        &p.a.p("core.sock"),
        &p.a.p("store"),
        &["--create-store".into()],
    )
    .unwrap_or_else(|e| panic!("create on host A: {e}"));
    let id = store_id_of(&d);
    assert!(matches!(
        must(&d.sock, Message::PolicyApply { policy: policy(id) }),
        Message::PolicyApplied { .. }
    ));
    assert_eq!(must(&d.sock, Message::VaultInit), Message::ControlOk);
    d.proc.stop();
    let (ckpt, ckey, ksock) = checkpoint_store(&p.b, id, false);
    let _exp = p.b.export(CKPT_PORT, &ksock);
    let a_k = p.a.p("k.sock");
    let _imp = p.a.import(&a_k, &p.b, CKPT_PORT);
    write_secret_file(&p.a.p("pub.seed"), &PUBLISHER_SEED);
    let ck = |sock: &Path, seed: &Path| -> Vec<String> {
        vec![
            "--checkpoint-socket".into(),
            sock.display().to_string(),
            "--checkpoint-key".into(),
            ckey.clone(),
            "--checkpoint-publisher-seed-file".into(),
            seed.display().to_string(),
            "--checkpoint-hardened".into(),
        ]
    };
    let d = start_daemon(
        &p.a,
        "ccsd",
        &p.a.p("core.sock"),
        &p.a.p("store"),
        &[
            vec!["--store-id".to_string(), hex(&id)],
            ck(&a_k, &p.a.p("pub.seed")),
        ]
        .concat(),
    )
    .unwrap_or_else(|e| panic!("host A with checkpoints: {e}"));
    import(&p.a, &d.sock, "/db/one");
    assert_eq!(
        checkpoint_count(&p.b),
        1,
        "one commit on host A, one checkpoint on host B"
    );
    let old = p.ctl("old.vault");
    transfer(&p.a.p("store/vault.db"), &old);
    let snapshot = p.ctl("sink-snapshot");
    let st = Command::new("cp")
        .arg("-a")
        .arg(p.b.p("sink"))
        .arg(&snapshot)
        .status()
        .unwrap();
    assert!(st.success());
    import(&p.a, &d.sock, "/db/two");
    assert_eq!(checkpoint_count(&p.b), 2);
    let new = p.ctl("new.vault");
    transfer(&p.a.p("store/vault.db"), &new);
    d.proc.stop();
    println!("host A committed twice; host B's sink holds both checkpoints");

    // Host B restores. Its own publisher seed and the software KEK of the
    // store are provisioned to it with the backups.
    write_secret_file(&p.b.p("pub.seed"), &PUBLISHER_SEED);
    private(&p.b.p("backups"));
    for (f, n) in [(&old, "old.vault"), (&new, "new.vault")] {
        transfer(f, &p.b.p(&format!("backups/{n}")));
    }
    let restore = |name: &str, backup: &str| -> (bool, String) {
        let t = private(&p.b.p(name));
        private(&t.join("kek"));
        transfer(
            &p.a.p("store/kek/software.kek"),
            &t.join("kek/software.kek"),
        );
        std::fs::set_permissions(
            t.join("kek/software.kek"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        p.b.run(
            &restore_argv(
                &p.b.p(&format!("backups/{backup}")),
                &t,
                id,
                &ck(&p.b.p("k.sock"), &p.b.p("pub.seed")),
            ),
            None,
        )
    };
    let (ok, t) = restore("t1", "old.vault");
    assert!(
        !ok && t.contains("StaleBackup"),
        "old backup on host B: {t}"
    );
    let (ok, t) = restore("t2", "new.vault");
    assert!(ok, "newest backup on host B: {t}");
    assert!(t.contains("restored incarnation 1 -> 2"), "{t}");
    assert!(t.contains("freshness proven"), "{t}");
    println!(
        "host B: the old backup is refused StaleBackup, the newest restores with freshness proven"
    );

    // A stale sink snapshot is put back on host B.
    let mut _ckpt = ckpt;
    if defeat {
        _ckpt.kill();
        let (k2, _, _) = checkpoint_store(&p.b, id, true);
        _ckpt = k2;
    }
    let snap_on_b = p.b.p("sink-snapshot");
    let st = Command::new("cp")
        .arg("-a")
        .arg(&snapshot)
        .arg(&snap_on_b)
        .status()
        .unwrap();
    assert!(st.success());
    let (ok, t) = p.b.sh(&format!(
        "chmod -R u+rwx '{s}' && rm -rf '{s}'/* && cp -a '{n}'/. '{s}'/",
        s = p.b.p("sink").display(),
        n = snap_on_b.display()
    ));
    assert!(ok, "{t}");
    assert_eq!(
        checkpoint_count(&p.b),
        1,
        "the stale snapshot is in place on host B"
    );
    let (ok, t) = restore("t3", "old.vault");
    println!(
        "stale sink snapshot on host B, old backup: ok {ok}: {}",
        t.lines().last().unwrap_or("")
    );
    Fresh {
        stale_refused: !ok && t.contains("CheckpointUnavailable"),
        stale_text: t,
    }
}

#[test]
#[ignore = "two-host hand run: starts Docker containers (no nested containers in CI)"]
fn two_hosts_external_freshness_restore_refuses_a_stale_sink_snapshot() {
    let f = freshness(false);
    assert!(
        f.stale_refused,
        "a stale sink snapshot must be refused: {}",
        f.stale_text
    );
    println!("PASS two_hosts_external_freshness_restore_refuses_a_stale_sink_snapshot");
}

/// The defeat run: with the checkpoint store's head check off, the same stale
/// snapshot on host B passes, so the assertion of the test above fails.
#[test]
#[ignore = "two-host hand run: starts Docker containers (no nested containers in CI)"]
fn defeat_run_two_hosts_a_store_without_the_head_check_believes_the_stale_snapshot() {
    let f = freshness(true);
    assert!(
        !f.stale_refused,
        "the defeated store refused: {}",
        f.stale_text
    );
    assert!(
        f.stale_text.contains("freshness proven"),
        "{}",
        f.stale_text
    );
    println!(
        "PASS defeat_run_two_hosts_a_store_without_the_head_check_believes_the_stale_snapshot"
    );
}

// ---- the evidence check ----------------------------------------------------

/// The defeat run of the host check: both sides in one network namespace with
/// one directory and one identity. The check refuses it as two-host evidence.
#[test]
#[ignore = "two-host hand run: starts Docker containers (no nested containers in CI)"]
fn defeat_run_one_network_namespace_and_one_identity_is_refused_as_two_host_evidence() {
    let why = match Pair::make("onens", true) {
        Ok(p) => panic!("one namespace was accepted as two hosts at tier {}", p.tier),
        Err(e) => e.1.clone(),
    };
    let all = why.join("; ");
    for want in [
        "network namespace",
        "network address",
        "host identity",
        "disk",
    ] {
        assert!(all.contains(want), "no refusal for {want}: {all}");
    }
    println!(
        "PASS defeat_run_one_network_namespace_and_one_identity_is_refused_as_two_host_evidence"
    );
}
