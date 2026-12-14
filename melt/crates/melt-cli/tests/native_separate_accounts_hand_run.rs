//! `accounts: separate` with `provider: fastenv`, on a disposable host with real accounts and one real
//! `fastenv serve` per workload account (feature `melt-fastenv-separate-accounts`, "Separate accounts on the fastenv
//! provider" in `docs/design/deploy.md`). Advisory, and never run in CI: the CI host has one account, by owner
//! decision of 25 November 2026. CI proves the routing with the accounts as UIDs of one process
//! (`tests/native_separate_accounts.rs`).
//!
//! REAL: the shipped `melt` binary (a debug build, for its test hooks) as the administrator with `CAP_SETUID`,
//! `CAP_SETGID`, `CAP_CHOWN` and `CAP_KILL`; one real `fastenv serve` and `fastenv watchdog` per workload account,
//! each started by the operator as that account with the fastenv host grant, a delegated cgroup subtree, a socket
//! directory the account owns, an endpoint table of its own and a recorded `native-service` profile run; a real
//! `melt registry serve` the deploy pushes the probe image to and each server pulls it from; a local TLS server the
//! endpoint tables declare as the outside egress endpoint `egress.test:<port>`; and, started by the broker test itself
//! as "Operator order" in `docs/design/deploy.md` says, real `ccsd`, `ccsd-seal-service` and `ccsd-ctl session keep`
//! running `ccsd-pg-broker` as BROKER for WA's session, on Postgres from `melt_runtime::testpg`. The kernel's answer
//! about each process comes from `/proc/<pid>/status`, and CCSD's audit from its journal.
//!
//! NOT REAL / NOT COVERED: the host is a throwaway container whose root made the accounts and delegated each
//! account's cgroup subtree; its root is the container's, not the host's. Postgres runs as the administrator, as in
//! `tests/separate_accounts_deploy_hand_run.rs`: it is the test's fixture, not a workload. The outside endpoint's name
//! resolves to loopback through the container's `/etc/hosts`.
//!
//! The driver `tests/native_separate_accounts_hand_run.sh` builds every binary and the probe, makes the container,
//! starts the servers and runs this file, so a run is one command:
//!
//! ```text
//! bash melt/crates/melt-cli/tests/native_separate_accounts_hand_run.sh all [LOG]
//! ```
//!
//! By hand, run as the administrator, with the four capabilities in the effective and ambient sets:
//!
//! ```text
//! setpriv --reuid ADMIN --regid ADMIN --clear-groups --inh-caps +setuid,+setgid,+chown,+kill \
//!   --ambient-caps +setuid,+setgid,+chown,+kill env \
//!   FASTENV_ACCOUNTS_UIDS=ADMIN,BROKER,WA,WB \
//!   FASTENV_ACCOUNTS_SOCKETS=<WA's fastenv socket>,<WB's fastenv socket> \
//!   FASTENV_ACCOUNTS_TOKENS=<WA's token file>,<WB's token file> \
//!   FASTENV_ACCOUNTS_WIRE_CONFIGS=<WA's fastenv operator file>,<WB's> \
//!   FASTENV_ACCOUNTS_CGROUPS=<the cgroup WA's server puts its jobs under>,<WB's> \
//!   FASTENV_ACCOUNTS_WORK=<a writable directory every account can walk> \
//!   FASTENV_ACCOUNTS_REGISTRY=http://127.0.0.1:<port> \
//!   FASTENV_ACCOUNTS_PROBE=<image ref with digest> FASTENV_ACCOUNTS_PROBE_LAYOUT=<its OCI layout> \
//!   FASTENV_ACCOUNTS_EGRESS=<declared host:port>=<its listen port>,<undeclared host:port>=<a listen port> \
//!   FASTENV_ACCOUNTS_BROKER=<WA's broker endpoint directory>,<the provider volume over it> \
//!   MELT_TEST_RUNTIME_ROOT=<testpg's root, with the seeded image store> \
//!   <test binary> --ignored --test-threads=1
//! ```
//!
//! `fastenv` must be on `PATH`: `melt deploy` runs each account's client under `fastenv run-enrolled`, as the
//! account, which enrolls the client as the principal `melt-deploy` of the account's operator file and writes its
//! token to the account's token file. Each token file's directory must be the account's to write. `ccsd`, `ccsd-ctl`,
//! `ccsd-pg-broker` and `ccsd-seal-service` must be built next to `melt`.
//!
//! The probe image is `melt image build --binary` of `tests/fixtures/fastenv_accounts_probe.rs`, so its entrypoint is
//! `/app/probe`. It serves three commands: `sleep` answers TCP on 9100 (the services' health check) until stopped,
//! `pg` logs in through the broker socket its `MELT_DB_*` settings name, with no password, and exits 0 on success,
//! and `connect <host:port>` sends a TLS ClientHello through the job's relay listen port that `MELT_OUTSIDE_EGRESS`
//! names and exits 0 on a ServerHello. Both servers register the provider volume named in `FASTENV_ACCOUNTS_BROKER`
//! over WA's broker directory, read-only, so job B can try A's socket.
//!
//! The tests fail, never skip, when an account, a variable or a capability is missing.

use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ccsd_core::audit::{Action as AuditAction, AuditRecord, OUTCOME_ALLOWED};

#[derive(Clone, Copy, Debug)]
struct Accounts {
    admin: u32,
    broker: u32,
    wa: u32,
    wb: u32,
}

fn var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is required (see the header)"))
}

fn pair(name: &str) -> (String, String) {
    let v = var(name);
    let (a, b) = v
        .split_once(',')
        .unwrap_or_else(|| panic!("{name} names two values, got {v:?}"));
    (a.to_string(), b.to_string())
}

fn gid_of(uid: u32) -> Option<u32> {
    // SAFETY: getpwuid returns null or a pointer into libc's static buffer, read at once.
    unsafe {
        let pw = libc::getpwuid(uid);
        (!pw.is_null()).then(|| (*pw).pw_gid)
    }
}

/// One `Name:\t...` line of `/proc/<pid>/status`.
fn status_line(pid: i32, key: &str) -> String {
    fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap_or_default()
        .lines()
        .find_map(|l| {
            l.strip_prefix(&format!("{key}:"))
                .map(|v| v.trim().to_string())
        })
        .unwrap_or_default()
}

fn ids(text: &str) -> Vec<u32> {
    text.split_whitespace()
        .map(|u| u.parse().unwrap())
        .collect()
}

/// The program a process runs and its first arguments, for the log.
fn cmdline(pid: i32) -> String {
    let c = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    String::from_utf8_lossy(&c)
        .replace('\0', " ")
        .chars()
        .take(120)
        .collect()
}

/// The accounts of this host, and this process as the administrator with the four capabilities.
fn accounts() -> Accounts {
    let v = var("FASTENV_ACCOUNTS_UIDS");
    let u: Vec<u32> = v.split(',').map(|s| s.parse().expect("a UID")).collect();
    let [admin, broker, wa, wb] = u[..] else {
        panic!("FASTENV_ACCOUNTS_UIDS needs four UIDs, got {v:?}");
    };
    let all = [admin, broker, wa, wb];
    for (i, a) in all.iter().enumerate() {
        assert!(*a != 0 && gid_of(*a).is_some(), "UID {a} has no account");
        assert!(!all[..i].contains(a), "UID {a} is named twice");
    }
    let me = std::process::id() as i32;
    assert_eq!(ids(&status_line(me, "Uid")), vec![admin; 4], "run as ADMIN");
    let want = (1u64 << 0) | (1 << 5) | (1 << 6) | (1 << 7);
    for set in ["CapEff", "CapAmb"] {
        let held = u64::from_str_radix(&status_line(me, set), 16).unwrap();
        assert_eq!(
            held & want,
            want,
            "{set} lacks one of the four capabilities"
        );
    }
    Accounts {
        admin,
        broker,
        wa,
        wb,
    }
}

fn work(tag: &str) -> PathBuf {
    let d = PathBuf::from(var("FASTENV_ACCOUNTS_WORK"))
        .join(format!("fastenv-accounts-{}-{tag}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
    d
}

/// The two-account spec, written to `dir/<name>.yaml`: `workloads` name their accounts.
fn spec(dir: &Path, name: &str, a: Accounts, sockets: (&str, &str), workloads: &str) -> PathBuf {
    let (ta, tb) = pair("FASTENV_ACCOUNTS_TOKENS");
    let (wa_cfg, wb_cfg) = pair("FASTENV_ACCOUNTS_WIRE_CONFIGS");
    let (cg, _) = pair("FASTENV_ACCOUNTS_CGROUPS");
    let registry = var("FASTENV_ACCOUNTS_REGISTRY");
    // One runtime root, so one deploy record, for every test: the servers outlive a test, and a server refuses to
    // adopt a service another record made.
    let root = PathBuf::from(var("FASTENV_ACCOUNTS_WORK")).join("melt");
    let text = format!(
        "release: r1\nprovider: fastenv\ntier: grant\naccounts: separate\nfastenv:\n  registry: '{registry}'\n  accounts:\n    - {{uid: {wa}, socket: {sa}, token_file: {ta}, deployment: wa, wire_config: {wa_cfg}, principal: melt-deploy}}\n    - {{uid: {wb}, socket: {sb}, token_file: {tb}, deployment: wb, wire_config: {wb_cfg}, principal: melt-deploy}}\nruntime:\n  root: {r}\n  cgroup: {cg}\n{workloads}",
        wa = a.wa,
        wb = a.wb,
        sa = sockets.0,
        sb = sockets.1,
        r = root.display(),
    );
    let file = dir.join(format!("{name}.yaml"));
    fs::write(&file, text).unwrap();
    eprintln!(
        "spec {}:\n{}",
        file.display(),
        fs::read_to_string(&file).unwrap()
    );
    file
}

/// One probe workload on `account`, under a `kind:` heading of its own.
fn probe(kind: &str, name: &str, account: u32, args: &str, extra: &str) -> String {
    let image = var("FASTENV_ACCOUNTS_PROBE");
    let layout = var("FASTENV_ACCOUNTS_PROBE_LAYOUT");
    let health = if kind == "services" {
        "    health: {kind: tcp, port: 9100}\n"
    } else {
        ""
    };
    format!(
        "{kind}:\n  - name: {name}\n    image: '{image}'\n    layout: {layout}\n    entrypoint: [/app/probe, {args}]\n    profile: native-service\n    limits: {{memory_mb: 64, pids: 64, cpu_millis: 500, disk_mb: 64}}\n{health}    account: {account}\n{extra}"
    )
}

/// A service on each account: `wa` on WA, `wb` on WB.
fn two_services(a: Accounts) -> String {
    probe("services", "wa", a.wa, "sleep", "")
        + &probe("services", "wb", a.wb, "sleep", "").replace("services:\n", "")
}

fn melt(args: &[&str], spec: &Path, env: &[(&str, &str)]) -> (i32, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_melt"));
    cmd.arg("deploy").args(args).arg(spec);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let code = out.status.code().unwrap_or(-1);
    eprintln!(
        "$ melt deploy {args:?} {} -> {code}\n{text}",
        spec.display()
    );
    (code, text)
}

/// `melt deploy stop` of `spec`, which must end every workload it started.
fn stop(spec: &Path, env: &[(&str, &str)]) {
    let (code, out) = melt(&["stop"], spec, env);
    assert_eq!(code, 0, "{out}");
}

/// Every pid in a cgroup subtree.
fn pids_under(cgroup: &Path) -> Vec<i32> {
    let mut out = Vec::new();
    if let Ok(text) = fs::read_to_string(cgroup.join("cgroup.procs")) {
        out.extend(text.lines().filter_map(|l| l.parse::<i32>().ok()));
    }
    if let Ok(entries) = fs::read_dir(cgroup) {
        for e in entries.flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                out.extend(pids_under(&e.path()));
            }
        }
    }
    out
}

/// Waits up to `secs` for no process to be left under `cgroup`.
fn emptied(cgroup: &Path, secs: u64) -> Vec<i32> {
    let until = Instant::now() + Duration::from_secs(secs);
    loop {
        let left = pids_under(cgroup);
        if left.is_empty() || Instant::now() >= until {
            return left;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn sockets() -> (String, String) {
    pair("FASTENV_ACCOUNTS_SOCKETS")
}

/// The declared outside endpoint and its listen port, and the undeclared one and a listen port.
fn egress() -> ((String, String), (String, String)) {
    let (d, u) = pair("FASTENV_ACCOUNTS_EGRESS");
    let split = |e: &str| {
        let (h, p) = e.split_once('=').unwrap_or_else(|| {
            panic!("FASTENV_ACCOUNTS_EGRESS names host:port=listen_port, got {e:?}")
        });
        (h.to_string(), p.to_string())
    };
    (split(&d), split(&u))
}

/// Criterion: each account's client holds only its account's credentials, read from `/proc/self/status` inside the
/// client (the debug hook `MELT_TEST_ACCOUNT_CREDENTIALS` of `melt deploy plan`).
#[test]
#[ignore = "a hand run: needs real accounts and one fastenv serve per account (ci/not-run-in-ci.tsv)"]
fn each_account_client_runs_with_only_its_account_credentials() {
    let a = accounts();
    let dir = work("creds");
    let (sa, sb) = sockets();
    let file = spec(&dir, "plan", a, (&sa, &sb), &two_services(a));
    let (code, out) = melt(&["plan"], &file, &[("MELT_TEST_ACCOUNT_CREDENTIALS", "1")]);
    assert_eq!(code, 0, "{out}");
    for uid in [a.wa, a.wb] {
        let gid = gid_of(uid).unwrap();
        let line = |key: &str| {
            let at = format!("account {uid} credentials: {key}:");
            out.lines()
                .find_map(|l| l.strip_prefix(&at).map(|v| v.trim().to_string()))
                .unwrap_or_else(|| panic!("no {at:?} in {out}"))
        };
        assert_eq!(ids(&line("Uid")), vec![uid; 4], "{uid}");
        assert_eq!(ids(&line("Gid")), vec![gid; 4], "{uid}");
        assert_eq!(line("Groups"), "", "{uid}: supplementary groups");
        for cap in ["CapEff", "CapPrm", "CapAmb"] {
            assert_eq!(
                u64::from_str_radix(&line(cap), 16).unwrap(),
                0,
                "{uid}: {cap}"
            );
        }
        assert_eq!(line("NoNewPrivs"), "1", "{uid}");
    }
    // The plan reached each account's own server: its preflight answered for that account's workload.
    for (uid, w) in [(a.wa, "wa"), (a.wb, "wb")] {
        assert!(
            out.contains(&format!("account {uid} (fastenv.accounts[")) && out.contains(w),
            "{out}"
        );
    }
}

/// Criterion: a socket directory a real other account owns is refused by name before any request.
#[test]
#[ignore = "a hand run: needs real accounts and one fastenv serve per account (ci/not-run-in-ci.tsv)"]
fn a_socket_directory_another_real_account_owns_is_refused() {
    let a = accounts();
    let dir = work("dir-owner");
    let (_, sb) = sockets();
    // A socket the administrator binds in a directory it then gives to BROKER: neither is WA's.
    let foreign = dir.join("foreign");
    fs::create_dir_all(&foreign).unwrap();
    let socket = foreign.join("fastenv.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::os::unix::fs::chown(&foreign, Some(a.broker), gid_of(a.broker)).unwrap();
    // Both accounts serve a workload: an entry that serves none is refused first, by name.
    let file = spec(
        &dir,
        "dir-owner",
        a,
        (socket.to_str().unwrap(), &sb),
        &two_services(a),
    );
    let (code, out) = melt(&[], &file, &[]);
    assert_eq!(code, 2, "{out}");
    assert!(
        out.contains(&format!(
            "fastenv.accounts[0].socket: its directory {} is owned by UID {}",
            foreign.display(),
            a.broker
        )),
        "{out}"
    );
    assert!(out.contains("nothing was changed"), "{out}");
}

/// Criteria: each job's host UID is its own account's, no two jobs share one, no process of the administrator runs
/// a job's program, each job reaches the declared outside endpoint through its own server's relay and an undeclared
/// host is refused, and `melt deploy stop` stops every account's services through that account's client.
#[test]
#[ignore = "a hand run: needs real accounts and one fastenv serve per account (ci/not-run-in-ci.tsv)"]
fn each_job_runs_as_its_own_account_reaches_egress_and_stops() {
    let a = accounts();
    let dir = work("jobs");
    let (sa, sb) = sockets();
    let ((declared, d_port), (undeclared, u_port)) = egress();
    let (cga, cgb) = pair("FASTENV_ACCOUNTS_CGROUPS");
    let file = spec(&dir, "services", a, (&sa, &sb), &two_services(a));
    let (code, out) = melt(&[], &file, &[]);
    assert_eq!(code, 0, "{out}");
    let mut seen: Vec<u32> = Vec::new();
    for (uid, cg) in [(a.wa, &cga), (a.wb, &cgb)] {
        let pids = pids_under(Path::new(cg));
        assert!(!pids.is_empty(), "no job process under {cg}");
        for pid in pids {
            let uids = ids(&status_line(pid, "Uid"));
            eprintln!(
                "job process under {cg}: pid {pid} Uid {uids:?} Groups [{}] CapEff {} NoNewPrivs {}: {}",
                status_line(pid, "Groups"),
                status_line(pid, "CapEff"),
                status_line(pid, "NoNewPrivs"),
                cmdline(pid)
            );
            assert_eq!(uids, vec![uid; 4], "pid {pid} under {cg}");
            assert_ne!(uids[0], a.admin, "pid {pid} runs as the administrator");
        }
        assert!(!seen.contains(&uid));
        seen.push(uid);
    }
    // No process of the administrator's account runs the probe, anywhere on the host.
    let admin_probes: Vec<String> = fs::read_dir("/proc")
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .filter(|p| ids(&status_line(*p, "Uid")).first() == Some(&a.admin))
        .map(|p| format!("{p} {}", cmdline(p)))
        .filter(|c| c.contains("/app/probe"))
        .collect();
    assert!(admin_probes.is_empty(), "{admin_probes:?}");
    let (code, out) = melt(&["status"], &file, &[]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = melt(&["stop"], &file, &[]);
    assert_eq!(code, 0, "{out}");
    for cg in [&cga, &cgb] {
        let left = emptied(Path::new(cg), 30);
        assert!(
            left.is_empty(),
            "a job still runs under {cg}: {left:?}: {out}"
        );
    }
    let (code, out) = melt(&["status"], &file, &[]);
    assert_eq!(code, 0, "{out}");
    assert!(!out.contains(" healthy"), "{out}");

    // Egress: a job on WA's server reaches the declared endpoint through its relay; one on WB's server that names an
    // undeclared host is refused.
    let file = spec(
        &dir,
        "egress-a",
        a,
        (&sa, &sb),
        &(probe(
            "jobs",
            "egress-a",
            a.wa,
            &format!("connect, '{declared}'"),
            &format!(
                "    egress: ['{declared}']\n    env: {{MELT_OUTSIDE_EGRESS: '{declared}={d_port}'}}\n"
            ),
        ) + &probe("services", "wb", a.wb, "sleep", "")),
    );
    let (code, out) = melt(&[], &file, &[]);
    assert_eq!(code, 0, "{out}");
    stop(&file, &[]);
    let file = spec(
        &dir,
        "egress-b",
        a,
        (&sa, &sb),
        &(probe(
            "jobs",
            "egress-b",
            a.wb,
            &format!("connect, '{undeclared}'"),
            &format!(
                "    egress: ['{undeclared}']\n    env: {{MELT_OUTSIDE_EGRESS: '{undeclared}={u_port}'}}\n"
            ),
        ) + &probe("services", "wa", a.wa, "sleep", "")),
    );
    let (code, out) = melt(&[], &file, &[]);
    assert_ne!(code, 0, "an undeclared host was reached: {out}");
    assert!(out.contains(&undeclared), "{out}");
    stop(&file, &[]);
}

// ---- the broker ---------------------------------------------------------------------------------------------

const ADMIN_DIGEST: [u8; 32] = [7; 32];
const PROVIDER: &str = "melt-pg";
const SCOPE: &str = "connect";
const SOCKET: u16 = 6573;

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A binary built next to `melt`: `ccsd`, `ccsd-ctl`, `ccsd-pg-broker`, `ccsd-seal-service`.
fn bin(name: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_BIN_EXE_melt"))
        .parent()
        .unwrap()
        .join(name);
    assert!(p.is_file(), "{} is not built", p.display());
    p
}

/// A child whose standard error is kept as text. Killed and reaped on drop.
struct Proc {
    child: Child,
    log: Arc<Mutex<String>>,
}

impl Proc {
    /// Start `cmd` with an empty environment and wait for a line holding `ready`.
    fn spawn(name: &str, mut cmd: Command, ready: &str) -> Proc {
        let mut child = cmd
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let log = Arc::new(Mutex::new(String::new()));
        let (tx, rx) = std::sync::mpsc::channel();
        let (sink, ready, tag) = (Arc::clone(&log), ready.to_string(), name.to_string());
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        std::thread::spawn(move || {
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                eprint!("[{tag}] {line}");
                sink.lock().unwrap().push_str(&line);
                if line.contains(&ready) {
                    let _ = tx.send(());
                }
                line.clear();
            }
        });
        if rx.recv_timeout(Duration::from_secs(90)).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{name} did not start: {}", log.lock().unwrap());
        }
        Proc { child, log }
    }

    fn log(&self) -> String {
        self.log.lock().unwrap().clone()
    }

    fn stop(&mut self) {
        // SAFETY: kill on the pid of our own child.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let until = Instant::now() + Duration::from_secs(30);
        while self.child.try_wait().unwrap().is_none() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            self.stop();
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn ctl(sock: &Path, args: &[&str], stdin: &[u8]) -> String {
    use std::io::Write;
    let mut child = Command::new(bin("ccsd-ctl"))
        .arg("--socket")
        .arg(sock)
        .args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut i = child.stdin.take().unwrap();
    let _ = i.write_all(stdin);
    drop(i);
    let o = child.wait_with_output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(o.status.success(), "ccsd-ctl {args:?}: {text}");
    text
}

/// CCSD as the administrator, with every account allowed at its socket and BROKER as its Postgres broker, and the
/// operator's `session keep` running `ccsd-pg-broker` as BROKER for WA's session in WA's broker directory.
struct Broker {
    store: PathBuf,
    session: String,
    _seal: Proc,
    _ccsd: Proc,
    keep: Proc,
}

impl Broker {
    fn start(
        a: Accounts,
        dir: &Path,
        pg: &melt_runtime::testpg::TestPg,
        db: &str,
        endpoint: &Path,
    ) -> Broker {
        let upstream = format!("{}:{}", pg.host, pg.port);
        let sock_dir = dir.join("sock");
        fs::create_dir_all(&sock_dir).unwrap();
        fs::set_permissions(&sock_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let sock = sock_dir.join("core.sock");
        let store = dir.join("store");
        fs::create_dir_all(&store).unwrap();
        fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
        let seal_dir = dir.join("seal");
        let mut c = Command::new(bin("ccsd-seal-service"));
        c.arg("--dir")
            .arg(seal_dir.join("key"))
            .arg("--socket")
            .arg(seal_dir.join("seal.sock"))
            .args(["--allow-uid", &a.admin.to_string()]);
        fs::create_dir_all(&seal_dir).unwrap();
        let seal = Proc::spawn("ccsd-seal-service", c, "listening on");
        let seal_key = seal
            .log()
            .lines()
            .find_map(|l| l.strip_prefix("ccsd-seal-service: public key "))
            .expect("the seal service's public key")
            .trim()
            .to_string();
        let mut common = vec![
            "--store".to_string(),
            store.join("s").display().to_string(),
            "--seal-service".into(),
            seal_dir.join("seal.sock").display().to_string(),
            "--seal-service-uid".into(),
            a.admin.to_string(),
            "--seal-service-key".into(),
            seal_key,
        ];
        for u in [a.admin, a.broker, a.wa, a.wb] {
            common.extend(["--allow-uid".to_string(), u.to_string()]);
        }
        let spawn = |name: &str, extra: &[String]| {
            let mut cmd = Command::new(bin("ccsd"));
            cmd.arg("--socket").arg(&sock).args(&common).args(extra);
            let p = Proc::spawn(name, cmd, "listening on");
            fs::set_permissions(&sock, fs::Permissions::from_mode(0o666)).unwrap();
            p
        };
        let mut first = spawn(
            "ccsd-create",
            &[
                "--create-store".into(),
                "--admin".into(),
                a.admin.to_string(),
            ],
        );
        let created = first
            .log()
            .lines()
            .find(|l| l.contains("created store"))
            .map(str::to_string)
            .expect("created store line");
        let store_id = created.rsplit(' ').next().unwrap().to_string();
        let path = format!("/melt/db/wa_{}", std::process::id());
        // WA's session only: the policy names WA, never WB.
        let policy = format!(
            r#"{{"store_id":"{store_id}","policy_epoch":1,"roster_epoch":1,"rules":[{{"id":"db","kind":"allow","actions":["authorize"],"uids":[{wa}],"paths":["{path}"],"tiers":[1],"max_local_lifetime_secs":3600,"scopes":["{SCOPE}"],"destinations":["{upstream}"],"delivery_modes":["ccsd-proxy"]}}]}}"#,
            wa = a.wa,
        );
        let pf = store.join("policy.json");
        fs::write(&pf, policy).unwrap();
        ctl(&sock, &["policy", "apply", pf.to_str().unwrap()], b"");
        ctl(
            &sock,
            &[
                "vault",
                "import",
                "--path",
                &path,
                "--owner-uid",
                &a.wa.to_string(),
                "--tier",
                "1",
                "--provider",
                PROVIDER,
            ],
            format!("{}\n", pg.password).as_bytes(),
        );
        first.stop();
        let _ = fs::remove_file(&sock);
        let ccsd = spawn(
            "ccsd",
            &[
                "--store-id".into(),
                store_id,
                "--admin".into(),
                a.admin.to_string(),
                "--pg-broker".into(),
                format!("{}={PROVIDER}", a.broker),
            ],
        );
        // The operator's step: bind WA's session and run its broker as BROKER in WA's broker directory.
        let mut cmd = Command::new(bin("ccsd-ctl"));
        cmd.arg("--socket")
            .arg(&sock)
            .args(["session", "keep", "--workload", "pg-wa"])
            .args(["--uid", &a.wa.to_string(), "--path", &path])
            .args(["--destination", &upstream])
            .args(["--digest", &format!("sha256:{}", hex(&ADMIN_DIGEST))])
            .args(["--scope", SCOPE, "--lifetime-secs", "60"])
            .args(["--run-as", &a.broker.to_string(), "--"])
            .arg(bin("ccsd-pg-broker"))
            .arg("--core-socket")
            .arg(&sock)
            .args(["--broker-uid", &a.broker.to_string()])
            .arg("--socket-dir")
            .arg(endpoint)
            .args(["--socket-number", &SOCKET.to_string()])
            .args(["--upstream", &upstream])
            .args(["--path", &path, "--database", db])
            .args(["--role", melt_runtime::testpg::USER, "--scope", SCOPE]);
        let keep = Proc::spawn("session-keep", cmd, "listening on");
        // `session keep: bound a 60-second session <hex> on <path> for UID <uid>`.
        let session = keep
            .log()
            .split_whitespace()
            .find(|w| w.len() == 32 && w.bytes().all(|b| b.is_ascii_hexdigit()))
            .expect("session keep names the session it bound")
            .to_string();
        Broker {
            store,
            session,
            _seal: seal,
            _ccsd: ccsd,
            keep,
        }
    }

    /// Core's audit records of a refused database connection: `(principal UID, session, outcome)`.
    fn refused_connects(&self) -> Vec<(u32, String, u16)> {
        let mut out = Vec::new();
        ccsd_core::journal::replay_readonly(&self.store.join("s/journal.log"), |_, a| {
            if let Some(a) = a {
                let r = AuditRecord::decode(&a.bytes).unwrap();
                if r.action == AuditAction::DbConnect as u8 && r.outcome != OUTCOME_ALLOWED {
                    out.push((r.principal_uid, hex(&r.session_id), r.outcome));
                }
            }
            Ok(())
        })
        .unwrap();
        out
    }
}

/// Criterion: job A logs in to Postgres through its own broker with no password, and job B's connection to A's
/// broker socket is refused by core and audited.
#[test]
#[ignore = "a hand run: needs real accounts and one fastenv serve per account (ci/not-run-in-ci.tsv)"]
fn a_job_logs_in_through_its_own_broker_and_another_accounts_job_is_refused() {
    let a = accounts();
    let dir = work("broker");
    let (sa, sb) = sockets();
    let (endpoint, volume) = pair("FASTENV_ACCOUNTS_BROKER");
    let pg = melt_runtime::testpg::start();
    let db = format!("fa_{}", std::process::id());
    pg.psql(&format!("create database {db}"))
        .expect("create the database");
    let broker = Broker::start(a, &dir, &pg, &db, Path::new(&endpoint));
    // The broker runs as BROKER, with no group, capability or way back.
    let broker_pid = fs::read_dir("/proc")
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .find(|p| cmdline(*p).contains("ccsd-pg-broker --core-socket"))
        .expect("the broker process");
    eprintln!(
        "broker: pid {broker_pid} Uid {} Groups [{}] CapEff {}",
        status_line(broker_pid, "Uid"),
        status_line(broker_pid, "Groups"),
        status_line(broker_pid, "CapEff")
    );
    assert_eq!(ids(&status_line(broker_pid, "Uid")), vec![a.broker; 4]);
    // Both jobs name A's broker. Only A's account is the session's owner.
    let entry = format!(
        "    database: {{role: {}, name: {db}, endpoint: {endpoint}, socket: {SOCKET}, volume: {volume}}}\n",
        melt_runtime::testpg::USER
    );
    let file = spec(
        &dir,
        "pg-a",
        a,
        (&sa, &sb),
        &(probe("jobs", "pg-a", a.wa, "pg", &entry) + &probe("services", "wb", a.wb, "sleep", "")),
    );
    let (code, out) = melt(&[], &file, &[]);
    assert_eq!(code, 0, "job A did not log in through its broker: {out}");
    stop(&file, &[]);
    let before = broker.refused_connects();
    let file = spec(
        &dir,
        "pg-b",
        a,
        (&sa, &sb),
        &(probe("jobs", "pg-b", a.wb, "pg", &entry) + &probe("services", "wa", a.wa, "sleep", "")),
    );
    let (code, out) = melt(&[], &file, &[]);
    assert_ne!(code, 0, "job B logged in through A's broker: {out}");
    stop(&file, &[]);
    let after = broker.refused_connects();
    eprintln!(
        "core's refused database connections before job B: {before:?}; after: {after:?} (WA's session {})",
        broker.session
    );
    assert!(
        after.len() > before.len(),
        "CCSD audited no refused connection for job B's attempt: {}",
        broker.keep.log()
    );
    // Core audits the refusal under the UID of the process that asked it, BROKER, on WA's session. The record holds
    // no field for the workload's UID: job B's UID reaches core only as the connection's client UID, which core
    // compared with the session's owner, WA, and refused.
    let new = &after[before.len()..];
    assert!(
        new.iter()
            .any(|(uid, s, _)| *s == broker.session && *uid == a.broker),
        "no refusal on WA's session under BROKER's UID: {new:?}"
    );
}

/// Defeat run 2: WB's workloads pointed at WA's server, with the socket owner check off
/// (`MELT_DEFEAT_SKIP_SOCKET_OWNER`). The test plan expected both jobs on WA's UID. The first hand run (14 December
/// 2026) showed the next barrier instead: WA's server binds its socket mode 0600, so the kernel refuses WB's client
/// at the connect, before any request, and no job of WB's runs under WA's server. The run asserts that.
#[test]
#[ignore = "a hand run: needs real accounts and one fastenv serve per account (ci/not-run-in-ci.tsv)"]
fn defeat_run_wb_on_was_server_runs_both_jobs_as_wa() {
    let a = accounts();
    let dir = work("defeat-server");
    let (sa, _) = sockets();
    let (cga, _) = pair("FASTENV_ACCOUNTS_CGROUPS");
    // Two entries may not share a socket: WB's entry names a link to WA's socket.
    let link = dir.join("wb-link.sock");
    std::os::unix::fs::symlink(&sa, &link).unwrap();
    let file = spec(
        &dir,
        "defeat-server",
        a,
        (&sa, link.to_str().unwrap()),
        &two_services(a),
    );
    let defeat = [("MELT_DEFEAT_SKIP_SOCKET_OWNER", "1")];
    let (code, out) = melt(&[], &file, &defeat);
    let uids: Vec<u32> = pids_under(Path::new(&cga))
        .into_iter()
        .map(|p| ids(&status_line(p, "Uid"))[0])
        .collect();
    eprintln!("defeat deploy exit {code}; UIDs under WA's server: {uids:?}");
    assert_ne!(code, 0, "{out}");
    assert!(
        out.contains(&format!("account {} (fastenv.accounts[1]", a.wb))
            && out.contains(&format!(
                "cannot reach the fastenv service at {}: Permission denied",
                link.display()
            )),
        "WB's client was not refused at WA's socket: {out}"
    );
    assert!(out.contains("nothing was changed"), "{out}");
    assert!(
        !uids.contains(&a.wb) && uids.iter().all(|u| *u == a.wa),
        "a process of WB's runs under WA's server: {uids:?}\n{out}"
    );
    let _ = melt(&["stop"], &file, &defeat);
}

/// Defeat run 3: each account's client run in the administrator's process (`MELT_DEFEAT_ACCOUNT_CLIENT_IN_ADMIN`).
/// Each account's server serves its operator socket to its own UID only, so `fastenv run-enrolled` as the
/// administrator is refused there, the client gets no token, and the deploy fails naming each account with nothing
/// changed.
#[test]
#[ignore = "a hand run: needs real accounts and one fastenv serve per account (ci/not-run-in-ci.tsv)"]
fn defeat_run_a_client_in_the_administrators_process_is_refused_by_the_accounts_server() {
    let a = accounts();
    let dir = work("defeat-admin");
    let (sa, sb) = sockets();
    let file = spec(&dir, "defeat-admin", a, (&sa, &sb), &two_services(a));
    let (code, out) = melt(&[], &file, &[("MELT_DEFEAT_ACCOUNT_CLIENT_IN_ADMIN", "1")]);
    assert_ne!(code, 0, "{out}");
    for (i, uid) in [a.wa, a.wb].into_iter().enumerate() {
        assert!(
            out.contains(&format!("account {uid} (fastenv.accounts[{i}]")),
            "{out}"
        );
    }
    // One refusal at each account's operator socket.
    let refused = out
        .lines()
        .filter(|l| {
            l.starts_with("fastenv: run-enrolled: ")
                && l.ends_with("operator.sock: Permission denied (os error 13)")
        })
        .count();
    assert_eq!(
        refused, 2,
        "each account's server must refuse the administrator: {out}"
    );
    assert!(out.contains("nothing was changed"), "{out}");
}
