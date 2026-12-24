//! `melt deploy` with separate accounts, on a host that has them (feature
//! `melt-separate-accounts-for-ccsd-brokers-and-workloads`, criterion 1; "Separate accounts" in
//! `docs/design/deploy.md`; ccsd ADR 0035, item 14). Advisory, and never run in CI: the CI host has one account, by
//! owner decision of 25 November 2026 (`ccsd/docs/m5-evidence-record.md`).
//!
//! REAL: `melt deploy` as a process on melt-runtime's unprivileged tier, the shipped `ccsd`, `ccsd-ctl` and
//! `ccsd-pg-broker` as processes, Postgres from `melt_runtime::testpg`, four real Unix accounts and the kernel's
//! answer about each process's credentials (`/proc/<pid>/status`). The deploy declares `pg_rotation:`, so `melt
//! deploy` itself starts the rotation broker; its probe job logs in through that broker to Postgres with no
//! password; its web service answers HTTP.
//!
//! NOT REAL / NOT COVERED: Postgres is the test's own fixture and runs as the administrator's account (it is not a
//! workload of this deploy). The Postgres administrator's own broker is the operator's `ccsd-ctl session keep` as the
//! administrator, as in `tests/deploy_pg_rotation.rs`. No cgroup is delegated in the throwaway container, so the
//! unprivileged tier runs without one.
//!
//! The tests are `#[ignore]` and are declared in `ci/not-run-in-ci.tsv`. They run as the administrator's account with
//! the four capabilities an own-account workload takes, in a throwaway container whose root made the accounts:
//!
//! ```text
//! setpriv --reuid ADMIN --regid ADMIN --clear-groups --inh-caps +setuid,+setgid,+chown,+kill \
//!   --ambient-caps +setuid,+setgid,+chown,+kill env SEPARATE_ACCOUNTS_UIDS=ADMIN,BROKER,WORK_A,WORK_B \
//!   SEPARATE_ACCOUNTS_WORK=<a writable dir every account can walk> SEPARATE_ACCOUNTS_FIXTURES=<dir with the static
//!   probe and hello binaries> MELT_TEST_RUNTIME_ROOT=<testpg's root> <test binary> --ignored --test-threads=1
//! ```
//!
//! They fail, never skip, when an account, a variable or a capability is missing.
//!
//! - `separate_accounts_deploy_starts_each_workload_and_the_broker_under_its_own_uid`: one `melt deploy` of a spec
//!   with `accounts: separate`. The broker runs as BROKER, the web service as WORK_B, the probe job ran as WORK_A and
//!   logged in to Postgres through the broker, and no process of the administrator's account is a workload.
//!   `melt deploy stop` then stops the service and the broker and leaves no container directory.
//! - `defeat_run_a_workload_on_the_administrators_uid_is_refused_and_one_account_runs_it_as_the_administrator`: the
//!   same spec with the web service's user the administrator's UID is refused and starts nothing; and without
//!   `accounts: separate` the web service that names WORK_B runs as the administrator, as the one-account model
//!   always did, so the test tells the two apart.

#[path = "../../melt-runtime/tests/support/mod.rs"]
mod support;
mod support_ccsd;
#[allow(dead_code)]
mod support_ccsd_proc;

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use melt_runtime::testpg::{TestPg, USER};
use melt_runtime::TIER_CAP;
use support::*;
use support_ccsd_proc::{hex, text, unhex16, Proc, SealService};

const PATH: &str = "/melt/db/app_rw";
const ADMIN_PATH: &str = "/melt/db/postgres";
const ADMIN_ROTATION_PATH: &str = "/melt/db/app_rw-rotation-admin";
const PROV: &str = "melt-pg";
const SCOPE: &str = "connect";
const SOCKET: u16 = 6571;
const ROLE: &str = "app_rw";

#[derive(Clone, Copy, Debug)]
struct Accounts {
    admin: u32,
    broker: u32,
    work_a: u32,
    work_b: u32,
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

/// The real, effective, saved and file-system UIDs of `pid`, as the kernel reports them.
fn uids(pid: i32) -> Vec<u32> {
    status_line(pid, "Uid")
        .split_whitespace()
        .map(|u| u.parse().unwrap())
        .collect()
}

/// The accounts of this host, and this process as the administrator with the four capabilities. Fails, with the
/// reason, when this is not that host.
fn accounts() -> Accounts {
    let v = std::env::var("SEPARATE_ACCOUNTS_UIDS")
        .expect("SEPARATE_ACCOUNTS_UIDS=ADMIN,BROKER,WORK_A,WORK_B names the four accounts");
    let u: Vec<u32> = v.split(',').map(|s| s.parse().expect("a UID")).collect();
    let [admin, broker, work_a, work_b] = u[..] else {
        panic!("SEPARATE_ACCOUNTS_UIDS needs four UIDs, got {v:?}");
    };
    let all = [admin, broker, work_a, work_b];
    for (i, a) in all.iter().enumerate() {
        assert!(*a != 0 && gid_of(*a).is_some(), "UID {a} has no account");
        assert!(!all[..i].contains(a), "UID {a} is named twice");
    }
    let me = std::process::id() as i32;
    assert_eq!(
        uids(me),
        vec![admin; 4],
        "this hand run runs as the administrator's account, ADMIN"
    );
    // CAP_CHOWN 0, CAP_KILL 5, CAP_SETGID 6, CAP_SETUID 7, in the effective and the ambient set, so `melt deploy`
    // holds them too.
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
        work_a,
        work_b,
    }
}

fn work() -> PathBuf {
    PathBuf::from(std::env::var("SEPARATE_ACCOUNTS_WORK").expect("SEPARATE_ACCOUNTS_WORK"))
}

fn fixture(name: &str) -> Vec<u8> {
    let dir = std::env::var("SEPARATE_ACCOUNTS_FIXTURES").expect("SEPARATE_ACCOUNTS_FIXTURES");
    fs::read(Path::new(&dir).join(name)).unwrap_or_else(|e| panic!("fixture {name}: {e}"))
}

/// A binary built next to `melt`: `ccsd`, `ccsd-ctl`, `ccsd-pg-broker`.
fn bin(name: &str) -> PathBuf {
    let p = Path::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .parent()
        .unwrap()
        .join(name);
    assert!(p.is_file(), "{} is not built", p.display());
    p
}

fn pg() -> &'static TestPg {
    static PG: OnceLock<TestPg> = OnceLock::new();
    PG.get_or_init(melt_runtime::testpg::start)
}

fn su(sql: &str) -> String {
    pg().psql(sql).expect("superuser sql")
}

/// Runs `f` on a thread whose credentials are `uid`'s alone (the raw system call changes one thread, not the
/// process), as the administrator's CAP_SETUID allows. The test reads a workload's files this way.
fn as_uid<T: Send + 'static>(uid: u32, f: impl FnOnce() -> T + Send + 'static) -> T {
    let gid = gid_of(uid).unwrap();
    std::thread::spawn(move || {
        // SAFETY: raw set*id calls change this thread's credentials only. Nothing runs here after, but `f`.
        unsafe {
            assert_eq!(
                libc::syscall(libc::SYS_setgroups, 0, std::ptr::null::<u32>()),
                0
            );
            assert_eq!(libc::syscall(libc::SYS_setresgid, gid, gid, gid), 0);
            assert_eq!(libc::syscall(libc::SYS_setresuid, uid, uid, uid), 0);
        }
        f()
    })
    .join()
    .unwrap()
}

fn ctl(sock: &Path, args: &[&str], stdin: &[u8]) -> std::process::Output {
    use std::io::Write;
    let mut child = Command::new(bin("ccsd-ctl"))
        .arg("--socket")
        .arg(sock)
        .args(args)
        .env_clear()
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut i = child.stdin.take().unwrap();
    let _ = i.write_all(stdin);
    drop(i);
    child.wait_with_output().unwrap()
}

fn mkdir(p: &Path, mode: u32, owner: u32) -> PathBuf {
    fs::create_dir_all(p).unwrap();
    fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
    std::os::unix::fs::chown(p, Some(owner), gid_of(owner)).unwrap();
    p.to_path_buf()
}

/// Every process whose command line names `needle`, with its pid.
fn processes_naming(needle: &str) -> Vec<(i32, String)> {
    fs::read_dir("/proc")
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .filter_map(|pid| {
            let cmd = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
            let cmd = String::from_utf8_lossy(&cmd).replace('\0', " ");
            cmd.contains(needle).then_some((pid, cmd))
        })
        .collect()
}

struct Run {
    code: i32,
    text: String,
}

/// One host: Postgres, CCSD as the administrator with every account allowed at its socket, the Postgres
/// administrator's broker, and a deploy directory. `melt deploy` makes the rest.
struct Host {
    a: Accounts,
    dir: PathBuf,
    db: String,
    t: String,
    sock: PathBuf,
    app_ep: PathBuf,
    adm_ep: PathBuf,
    _ccsd: Proc,
    _seal: SealService,
    _adm_broker: Proc,
}

impl Host {
    fn new(tag: &str) -> Host {
        let a = accounts();
        let t = format!("{}_{tag}", std::process::id());
        let dir = mkdir(&work().join(format!("run-{t}")), 0o755, a.admin);
        for d in ["cache", "layout", "src"] {
            mkdir(&dir.join(d), 0o755, a.admin);
        }
        let sock_dir = mkdir(&dir.join("sock"), 0o755, a.admin);
        let store = mkdir(&dir.join("store"), 0o700, a.admin);
        // The broker's endpoint is the broker's own; its workload walks into it to the socket (mode 0666).
        let app_ep = mkdir(&dir.join("app"), 0o755, a.broker);
        let adm_ep = mkdir(&dir.join("adm"), 0o700, a.admin);
        let db = format!("pdb_{t}");
        su(&format!("create database {db}"));
        let upstream = format!("{}:{}", pg().host, pg().port);
        let sock = sock_dir.join("core.sock");
        let s = |x: &Path| x.display().to_string();
        // No software seal is left: the store's KEK lives in a seal service run as the administrator (feature
        // `ccsd-software-seal-retired`, ccsd ADR 0022).
        let seal = SealService::start(&mkdir(&dir.join("seal"), 0o700, a.admin));
        let mut common = vec![
            "--store".to_string(),
            s(&store.join("s")),
            "--allow-uid".into(),
            a.admin.to_string(),
            "--allow-uid".into(),
            a.broker.to_string(),
            "--allow-uid".into(),
            a.work_a.to_string(),
            "--allow-uid".into(),
            a.work_b.to_string(),
        ];
        common.extend(seal.ccsd_flags());
        let spawn = |extra: &[String]| {
            let mut cmd = Command::new(bin("ccsd"));
            cmd.arg("--socket").arg(&sock).args(&common).args(extra);
            let p = Proc::spawn(cmd, "listening on");
            fs::set_permissions(&sock, fs::Permissions::from_mode(0o666)).unwrap();
            p
        };
        let mut first = spawn(&[
            "--create-store".into(),
            "--admin".into(),
            a.admin.to_string(),
        ]);
        let created = first
            .log()
            .lines()
            .find(|l| l.contains("created store"))
            .map(str::to_string)
            .expect("created store line");
        let store_id = unhex16(created.rsplit(' ').next().unwrap());
        // The policy names the workload that connects, WORK_A, and the administrator's own broker. Never WORK_B.
        let policy = format!(
            r#"{{"store_id":"{}","policy_epoch":1,"roster_epoch":1,"rules":[{{"id":"db","kind":"allow","actions":["authorize"],"uids":[{},{}],"paths":["/melt/**"],"tiers":[1],"max_local_lifetime_secs":60,"scopes":["{SCOPE}"],"destinations":["{upstream}"],"delivery_modes":["ccsd-proxy"]}}]}}"#,
            hex(&store_id),
            a.admin,
            a.work_a
        );
        let pf = store.join("policy.json");
        fs::write(&pf, policy).unwrap();
        let o = ctl(&sock, &["policy", "apply", pf.to_str().unwrap()], b"");
        assert!(o.status.success(), "{:?}", text(&o));
        let o = ctl(
            &sock,
            &[
                "vault",
                "import",
                "--path",
                ADMIN_PATH,
                "--owner-uid",
                &a.admin.to_string(),
                "--tier",
                "1",
                "--provider",
                PROV,
            ],
            format!("{}\n", pg().password).as_bytes(),
        );
        assert!(o.status.success(), "{:?}", text(&o));
        first.stop();
        let _ = fs::remove_file(&sock);
        let ccsd = spawn(&[
            "--store-id".into(),
            hex(&store_id),
            "--admin".into(),
            a.admin.to_string(),
            "--pg-broker".into(),
            format!("{}={PROV}", a.admin),
            "--pg-broker".into(),
            format!("{}={PROV}", a.broker),
            "--rotation-provider".into(),
            PROV.into(),
            "--responder".into(),
            a.admin.to_string(),
        ]);
        let mut cmd = Command::new(bin("ccsd-ctl"));
        cmd.arg("--socket")
            .arg(&sock)
            .args(["session", "keep", "--workload", "pg-admin"])
            .args(["--uid", &a.admin.to_string(), "--path", ADMIN_PATH])
            .args(["--destination", &upstream])
            .args(["--digest", &format!("sha256:{}", hex(&[7u8; 32]))])
            .args(["--scope", SCOPE, "--"])
            .arg(bin("ccsd-pg-broker"))
            .arg("--core-socket")
            .arg(&sock)
            .args(["--broker-uid", &a.admin.to_string()])
            .arg("--socket-dir")
            .arg(&adm_ep)
            .args(["--socket-number", &SOCKET.to_string()])
            .args(["--upstream", &upstream])
            .args(["--path", ADMIN_PATH, "--database", &db])
            .args(["--role", USER, "--scope", SCOPE]);
        let adm_broker = Proc::spawn(cmd, "listening on");
        Host {
            a,
            dir,
            db,
            t,
            sock,
            app_ep,
            adm_ep,
            _ccsd: ccsd,
            _seal: seal,
            _adm_broker: adm_broker,
        }
    }

    fn root(&self) -> PathBuf {
        self.dir.join("runtime")
    }

    /// The probe job as `job_user`, the web service as `web_user`, and, with `rotation`, the `pg_rotation:` entry
    /// whose broker is BROKER's and whose workload is WORK_A. `separate` adds `accounts: separate`.
    fn spec(&self, separate: bool, rotation: bool, job_user: u32, web_user: u32) -> (String, u16) {
        let layout = self.dir.join("layout");
        let mut probe = Image::new(vec![vec![
            Entry::Dir("bin"),
            file("bin/probe", &fixture("probe"), 0o755),
            Entry::Dir("out"),
        ]]);
        probe.entrypoint = vec!["/bin/probe".into()];
        probe.env = vec!["PATH=/bin".into()];
        let mut hello = Image::new(vec![vec![
            Entry::Dir("bin"),
            file("bin/hello", &fixture("hello"), 0o755),
        ]]);
        hello.entrypoint = vec!["/bin/hello".into()];
        hello.env = vec!["HELLO_VERSION=v1".into(), "PATH=/bin".into()];
        let probe = write_image(&layout, &probe).digest;
        let hello = write_image(&layout, &hello).digest;
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut spec = format!(
            "release: r1\n{acc}runtime:\n  root: {root}\n  cgroup: /sys/fs/cgroup/melt-separate-accounts\n",
            acc = if separate { "accounts: separate\n" } else { "" },
            root = self.root().display(),
        );
        if rotation {
            spec.push_str(&format!(
                "jobs:\n  - name: probe\n    image: probe@{probe}\n    layout: {layout}\n    user: '{job_user}'\n    volumes: {{out: /out}}\n    timeout_secs: 60\n    env: {{PROBE_ANY_USER: '1'}}\n    database: {{role: {ROLE}, name: {db}, endpoint: {ep}, socket: {SOCKET}}}\n",
                layout = layout.display(),
                db = self.db,
                ep = self.app_ep.display(),
            ));
        }
        spec.push_str(&format!(
            "services:\n  - name: web\n    image: hello@{hello}\n    layout: {layout}\n    user: '{web_user}'\n    env: {{PORT: '{port}'}}\n    health: {{kind: http, port: {port}, path: /healthz, deadline_secs: 20}}\n",
            layout = layout.display(),
        ));
        if rotation {
            let t = &self.t;
            spec.push_str(&format!(
                "pg_rotation:\n  - role: {ROLE}\n    database: {db}\n    broker: {{endpoint: {ep}, socket: {SOCKET}}}\n    admin: {{role: {USER}, endpoint: {adm}, socket: {SOCKET}}}\n    ccsd_socket: {sock}\n    upstream: '{host}:{pgport}'\n    path: {PATH}\n    admin_path: {ADMIN_ROTATION_PATH}\n    group: g_{t}\n    blue: b_{t}\n    green: n_{t}\n    rotation_admin: a_{t}\n    broker_bin: {bin}\n    owner_uid: {owner}\n    broker_uid: {broker}\n",
                db = self.db,
                ep = self.app_ep.display(),
                adm = self.adm_ep.display(),
                sock = self.sock.display(),
                host = pg().host,
                pgport = pg().port,
                bin = bin("ccsd-pg-broker").display(),
                owner = self.a.work_a,
                broker = self.a.broker,
            ));
        }
        (spec, port)
    }

    fn melt(&self, args: &[&str]) -> Run {
        let out = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
            .args(args)
            .arg(self.dir.join("src/deploy.yaml"))
            .env("XDG_CACHE_HOME", self.dir.join("cache"))
            .env(TIER_CAP, "unprivileged")
            .output()
            .unwrap();
        let run = Run {
            code: out.status.code().unwrap_or(-1),
            text: format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        };
        println!(
            "$ melt {} -> {}\n{}",
            args.join(" "),
            run.code,
            run.text.trim_end()
        );
        run
    }

    fn deploy(&self, spec: &str) -> Run {
        fs::write(self.dir.join("src/deploy.yaml"), spec).unwrap();
        self.melt(&["deploy"])
    }

    /// The pid of the web service: the process running the hello program from this deploy's runtime root.
    fn web_pids(&self) -> Vec<i32> {
        let root = self.root().join("containers").display().to_string();
        processes_naming(&root)
            .into_iter()
            .filter(|(_, c)| c.contains("/bin/hello"))
            .map(|(p, _)| p)
            .collect()
    }

    fn info(&self, port: u16) -> String {
        use std::io::{Read, Write};
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(b"GET /info HTTP/1.0\r\nHost: x\r\n\r\n")
            .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if self.dir.join("src/deploy.yaml").exists() {
            let _ = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
                .args(["deploy", "stop"])
                .arg(self.dir.join("src/deploy.yaml"))
                .env("XDG_CACHE_HOME", self.dir.join("cache"))
                .env(TIER_CAP, "unprivileged")
                .output();
        }
    }
}

fn report(what: &str, pid: i32) {
    println!(
        "{what}: pid {pid} Uid {} Gid {} Groups [{}] CapEff {} CapAmb {} NoNewPrivs {}",
        status_line(pid, "Uid"),
        status_line(pid, "Gid"),
        status_line(pid, "Groups"),
        status_line(pid, "CapEff"),
        status_line(pid, "CapAmb"),
        status_line(pid, "NoNewPrivs"),
    );
}

#[test]
#[ignore = "a hand run: needs four real accounts on a disposable host (ci/not-run-in-ci.tsv)"]
fn separate_accounts_deploy_starts_each_workload_and_the_broker_under_its_own_uid() {
    let h = Host::new("own");
    let a = h.a;
    println!("accounts: {a:?}");
    let (spec, port) = h.spec(true, true, a.work_a, a.work_b);
    let run = h.deploy(&spec);
    assert_eq!(run.code, 0, "{}", run.text);
    assert!(
        run.text.contains("started ccsd-pg-broker in rotation mode"),
        "{}",
        run.text
    );

    // The broker `melt deploy` started runs as BROKER, all four IDs, with no group, capability or way back.
    let broker: i32 = fs::read_to_string(h.root().join("pg-rotation/app_rw.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    report("broker", broker);
    assert_eq!(uids(broker), vec![a.broker; 4]);
    assert_eq!(status_line(broker, "Groups"), "");
    assert_eq!(status_line(broker, "CapEff"), "0000000000000000");

    // The web service runs as WORK_B, from the kernel's view and its own.
    let web = h.web_pids();
    assert_eq!(web.len(), 1, "one web process: {web:?}");
    report("web service", web[0]);
    assert_eq!(uids(web[0]), vec![a.work_b; 4]);
    assert_eq!(status_line(web[0], "Groups"), "");
    assert_eq!(status_line(web[0], "CapEff"), "0000000000000000");
    assert_eq!(status_line(web[0], "CapAmb"), "0000000000000000");
    let info = h.info(port);
    assert!(info.contains(&format!("uid={}", a.work_b)), "{info}");

    // The probe job ran as WORK_A: its result file is WORK_A's, and it logged in through BROKER's broker to Postgres
    // as the blue login, with no password.
    let out = h.root().join("volumes/probe/out");
    let (owner, result) = as_uid(a.work_a, move || {
        let r = out.join("result");
        (
            fs::metadata(&r).unwrap().uid(),
            fs::read_to_string(&r).unwrap(),
        )
    });
    println!("probe job: /out/result owned by UID {owner}: {result}");
    assert_eq!(owner, a.work_a);
    assert_eq!(result, format!("user=b_{}", h.t));
    // The administrator's account cannot read the workload's volume.
    assert!(fs::read_dir(h.root().join("volumes/probe/out")).is_err());

    // CCSD's administrator runs no workload: no process of ADMIN's account runs a program from a container tree.
    let containers = h.root().join("containers").display().to_string();
    let admin_workloads: Vec<(i32, String)> = processes_naming(&containers)
        .into_iter()
        .filter(|(p, _)| uids(*p).first() == Some(&a.admin))
        .collect();
    assert!(admin_workloads.is_empty(), "{admin_workloads:?}");
    let mut admin_procs: Vec<String> = fs::read_dir("/proc")
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .filter(|p| uids(*p).first() == Some(&a.admin))
        .map(|p| {
            // The program's file name and its first arguments: enough to tell each process apart.
            let c = fs::read(format!("/proc/{p}/cmdline")).unwrap_or_default();
            let mut args = c
                .split(|b| *b == 0)
                .map(|a| String::from_utf8_lossy(a).into_owned());
            let prog = args.next().unwrap_or_default();
            let prog = prog.rsplit('/').next().unwrap_or_default().to_string();
            let rest: Vec<String> = args.take(4).collect();
            format!(
                "  {p} {prog} {}",
                rest.join(" ").chars().take(80).collect::<String>()
            )
        })
        .collect();
    admin_procs.sort();
    println!(
        "processes of the administrator's account (ADMIN {}):\n{}",
        a.admin,
        admin_procs.join("\n")
    );

    // Stop: the service and the broker end, and the container directories, the workload's own included, are gone.
    let stop = h.melt(&["deploy", "stop"]);
    assert_eq!(stop.code, 0, "{}", stop.text);
    let deadline = Instant::now() + Duration::from_secs(30);
    while !h.web_pids().is_empty() || fs::metadata(format!("/proc/{broker}")).is_ok() {
        assert!(
            Instant::now() < deadline,
            "the service or broker still runs"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let left: Vec<_> = fs::read_dir(h.root().join("containers"))
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    assert!(left.is_empty(), "container directories left: {left:?}");
    println!("stopped: the web service and the broker exited, no container directory left");
}

#[test]
#[ignore = "a hand run: needs four real accounts on a disposable host (ci/not-run-in-ci.tsv)"]
fn defeat_run_a_workload_on_the_administrators_uid_is_refused_and_one_account_runs_it_as_the_administrator(
) {
    let h = Host::new("defeat");
    let a = h.a;
    // Separate accounts with the web service on the administrator's UID: refused by name, nothing starts.
    let (spec, _) = h.spec(true, true, a.work_a, a.admin);
    let run = h.deploy(&spec);
    assert_ne!(run.code, 0, "{}", run.text);
    assert!(
        run.text.contains(&format!(
            "service web runs as UID {}, the deploying UID",
            a.admin
        )),
        "{}",
        run.text
    );
    assert!(h.web_pids().is_empty());
    assert!(!h.root().join("pg-rotation/app_rw.pid").exists());
    assert!(!h.app_ep.join(format!(".s.PGSQL.{SOCKET}")).exists());

    // The one-account model, the same web service naming WORK_B: it runs as the administrator. Without the feature's
    // switch the account a spec names is not the account that runs.
    let (spec, port) = h.spec(false, false, a.work_a, a.work_b);
    let run = h.deploy(&spec);
    assert_eq!(run.code, 0, "{}", run.text);
    let web = h.web_pids();
    assert_eq!(web.len(), 1, "{web:?}");
    report("one-account web service", web[0]);
    assert_eq!(uids(web[0]), vec![a.admin; 4]);
    assert!(h.info(port).contains(&format!("uid={}", a.admin)));
    let stop = h.melt(&["deploy", "stop"]);
    assert_eq!(stop.code, 0, "{}", stop.text);
}
