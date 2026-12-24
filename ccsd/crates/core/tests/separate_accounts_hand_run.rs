//! Separate accounts, on a host that has them (feature `melt-separate-accounts-for-ccsd-brokers-and-workloads`,
//! ccsd ADR 0035, item 14). Advisory, and never run in CI: the CI host has one account, by owner decision of
//! 25 November 2026 (`ccsd/docs/m5-evidence-record.md`).
//!
//! REAL: the shipped `ccsd`, `ccsd-ctl` and `ccsd-pg-broker` as processes under four real Unix accounts, the kernel's
//! peer credentials, real file owners and modes, the system clock. NOT REAL: Postgres (the broker's upstream is a
//! closed port, since no login is made), and the workload (a thread of this test that holds the workload's UID and
//! sends the requests a taken-over workload would).
//!
//! The tests are `#[ignore]` and are declared in `ci/not-run-in-ci.tsv`. They run as root on a disposable host
//! (a container with the four accounts made first), with the UIDs in `SEPARATE_ACCOUNTS_UIDS`:
//!
//! ```text
//! SEPARATE_ACCOUNTS_UIDS=ADMIN,BROKER,WORK_A,WORK_B cargo test -p ccsd-core --test separate_accounts_hand_run -- --ignored --test-threads=1
//! ```
//!
//! They fail, never skip, when root, the variable or an account is missing.
//!
//! - `separate_accounts_a_workload_uid_is_refused_and_audited_and_reads_no_key_file`: CCSD runs as the administrator.
//!   A workload UID's policy change, vault import and session for a path its policy does not name are refused and
//!   audited under that UID. No workload or broker UID can open the store, the vault, the key file, the journal or a
//!   receipt key, and the owners and modes are asserted.
//! - `separate_accounts_a_broker_under_its_own_uid_is_kept_past_60_seconds`: `ccsd-ctl session keep`, run by the
//!   administrator for the workload's UID with `--run-as` the broker's UID, keeps the session 130 seconds. Every
//!   renewal is the administrator's and is audited, the broker runs as its own UID, and the administrator's UID
//!   runs no workload.
//! - `defeat_run_separate_accounts_with_the_workload_on_the_administrators_uid`: the same requests from a workload
//!   that is CCSD's administrator, as in the one-account model, succeed, and it reads every key file.

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

use std::io::{BufRead, BufReader};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ccsd_core::audit::{Action as AuditAction, AuditRecord, OUTCOME_ALLOWED};
use ccsd_protocol::{read_frame, write_frame, Frame, Message};

const PATH: &str = "/melt/db/app_rw";
const OTHER_PATH: &str = "/melt/db/other";
const DESTINATION: &str = "127.0.0.1:6553";
const DIGEST: &str = "sha256:0808080808080808080808080808080808080808080808080808080808080808";

struct Accounts {
    admin: u32,
    broker: u32,
    work_a: u32,
    work_b: u32,
}

/// The four accounts of the host. Fails, with the reason, when this is not a host that has them.
fn accounts() -> Accounts {
    // SAFETY: geteuid has no preconditions.
    assert_eq!(
        unsafe { libc::geteuid() },
        0,
        "this hand run needs root, on a disposable host"
    );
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
    Accounts {
        admin,
        broker,
        work_a,
        work_b,
    }
}

fn gid_of(uid: u32) -> Option<u32> {
    // SAFETY: getpwuid returns null or a pointer into libc's static buffer, read at once.
    unsafe {
        let pw = libc::getpwuid(uid);
        (!pw.is_null()).then(|| (*pw).pw_gid)
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex16(s: &str) -> [u8; 16] {
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap();
    }
    out
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A command that runs as `uid` with its own group and no supplementary groups.
fn as_user(uid: u32, mut cmd: Command) -> Command {
    cmd.uid(uid).gid(gid_of(uid).unwrap()).env_clear();
    cmd
}

fn chown(path: &Path, uid: u32) {
    std::os::unix::fs::chown(path, Some(uid), gid_of(uid)).unwrap();
}

/// Runs `f` on a thread whose credentials are `uid`'s alone (the raw system call changes one thread, not the process),
/// so the socket peer core sees is that account. The workload of these tests.
fn as_uid_thread<T: Send + 'static>(uid: u32, f: impl FnOnce() -> T + Send + 'static) -> T {
    let gid = gid_of(uid).unwrap();
    std::thread::spawn(move || {
        // SAFETY: raw setresgid and setresuid change this thread's credentials only. Nothing runs here after, but `f`.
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

/// One request frame as the calling thread's UID.
fn call(socket: &Path, message: Message) -> Message {
    let mut s = UnixStream::connect(socket).expect("connect to core");
    s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
    let mut request_id = [0u8; 16];
    getrandom::fill(&mut request_id).unwrap();
    write_frame(
        &mut s,
        &Frame {
            request_id,
            message,
        },
    )
    .unwrap();
    read_frame(&mut s).unwrap().message
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn policy_json(store_id: &[u8; 16], epoch: u64, uids: &[u32]) -> String {
    let uids: Vec<String> = uids.iter().map(u32::to_string).collect();
    format!(
        r#"{{"store_id":"{}","policy_epoch":{epoch},"roster_epoch":1,"rules":[{{"id":"melt-db","kind":"allow","actions":["authorize"],"uids":[{}],"paths":["{PATH}"],"tiers":[1],"max_local_lifetime_secs":60,"scopes":["connect"],"destinations":["{DESTINATION}"],"delivery_modes":["ccsd-proxy"]}}]}}"#,
        hex(store_id),
        uids.join(",")
    )
}

/// The shipped `ccsd` as the administrator's account, with its store, socket and receipt key.
struct Host {
    child: Child,
    stderr: Arc<Mutex<String>>,
    socket: PathBuf,
    base: tempfile::TempDir,
    store_id: [u8; 16],
}

impl Host {
    /// CCSD runs as `admin_uid`, which is the administrator. Everyone named in `allow` may open its socket.
    fn start(a: Accounts, admin_uid: u32, allow: &[u32]) -> Host {
        let base = tempfile::tempdir().unwrap();
        // Everyone can walk to the socket. Only the administrator's account can enter the store.
        std::fs::set_permissions(base.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let store = base.path().join("store");
        std::fs::create_dir(&store).unwrap();
        std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o700)).unwrap();
        chown(&store, admin_uid);
        let run = base.path().join("run");
        std::fs::create_dir(&run).unwrap();
        std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o755)).unwrap();
        chown(&run, admin_uid);
        // The receipt key an operator makes for CCSD's account alone.
        let receipt = store.join("receipt.key");
        std::fs::write(&receipt, "00".repeat(32)).unwrap();
        std::fs::set_permissions(&receipt, std::fs::Permissions::from_mode(0o600)).unwrap();
        chown(&receipt, admin_uid);
        let socket = run.join("core.sock");
        let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
        cmd.arg("--socket")
            .arg(&socket)
            .args(["--test-software-seal", "--store"])
            .arg(store.join("s"))
            .arg("--create-store")
            .args(["--admin", &admin_uid.to_string()])
            .args(["--responder", &admin_uid.to_string()])
            .args(["--pg-broker", &format!("{}=melt-pg", a.broker)]);
        for u in allow {
            cmd.args(["--allow-uid", &u.to_string()]);
        }
        let mut child = as_user(admin_uid, cmd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start ccsd");
        let stderr = Arc::new(Mutex::new(String::new()));
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        let sink = Arc::clone(&stderr);
        std::thread::spawn(move || {
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                sink.lock().unwrap().push_str(&line);
                line.clear();
            }
        });
        let deadline = Instant::now() + Duration::from_secs(120);
        while !stderr.lock().unwrap().contains("listening on") {
            assert!(
                Instant::now() < deadline && child.try_wait().unwrap().is_none(),
                "ccsd did not start: {}",
                stderr.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        // The socket is the one door every allowed account opens.
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666)).unwrap();
        let err = stderr.lock().unwrap().clone();
        let line = err.lines().find(|l| l.contains("created store")).unwrap();
        let store_id = unhex16(line.rsplit(' ').next().unwrap());
        Host {
            child,
            stderr,
            socket,
            base,
            store_id,
        }
    }

    fn store(&self) -> PathBuf {
        self.base.path().join("store")
    }

    /// `ccsd-ctl` as `uid`, with the socket named.
    fn ctl(&self, uid: u32, args: &[&str], stdin: &[u8]) -> Output {
        let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak());
        cmd.arg("--socket").arg(&self.socket).args(args);
        let mut child = as_user(uid, cmd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run ccsd-ctl");
        {
            use std::io::Write;
            let mut si = child.stdin.take().unwrap();
            let _ = si.write_all(stdin);
        }
        child.wait_with_output().unwrap()
    }

    /// The administrator applies a policy that names `uids` for [`PATH`], as a file only it can read.
    fn apply_policy(&self, uid: u32, epoch: u64, uids: &[u32]) -> Output {
        let file = self.base.path().join(format!("policy-{uid}-{epoch}.json"));
        std::fs::write(&file, policy_json(&self.store_id, epoch, uids)).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        self.ctl(uid, &["policy", "apply", file.to_str().unwrap()], b"")
    }

    fn audit(&self) -> Vec<AuditRecord> {
        let mut out = Vec::new();
        // Read as root: the journal is the administrator's, and 0600.
        ccsd_core::journal::replay_readonly(&self.store().join("s/journal.log"), |_, a| {
            if let Some(sa) = a {
                out.push(AuditRecord::decode(&sa.bytes).unwrap());
            }
            Ok(())
        })
        .unwrap();
        out
    }

    fn stop(mut self) -> Vec<AuditRecord> {
        // SAFETY: kill on the pid of our own child.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "ccsd did not stop");
            std::thread::sleep(Duration::from_millis(50));
        }
        self.audit()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        let _ = &self.stderr;
    }
}

/// Whether `uid` can open `path` for reading, asked of the kernel as that account.
fn can_read(uid: u32, path: &Path) -> bool {
    let p = path.to_path_buf();
    as_uid_thread(uid, move || std::fs::File::open(&p).is_ok())
}

fn can_list(uid: u32, dir: &Path) -> bool {
    let p = dir.to_path_buf();
    as_uid_thread(uid, move || std::fs::read_dir(&p).is_ok())
}

/// The key files of core's store and the receipt key.
fn key_files(host: &Host) -> Vec<PathBuf> {
    let s = host.store().join("s");
    vec![
        s.join("vault.db"),
        s.join("kek/software.kek"),
        s.join("journal.log"),
        host.store().join("receipt.key"),
    ]
}

/// What a request the workload sends comes to, as the kernel's UID of `uid`.
fn prepare(socket: &Path, uid: u32, path: &'static str, n: u8) -> Message {
    let socket = socket.to_path_buf();
    as_uid_thread(uid, move || {
        call(
            &socket,
            Message::SessionPrepare {
                service_id: [n; 16],
                incarnation_id: [n + 100; 16],
                nonce: [n + 50; 16],
                digest: [n + 7; 32],
                path: path.into(),
                tier: 1,
                assurance: 0,
                local_lifetime_secs: 60,
                upstream_lifetime_secs: None,
                scopes: vec!["connect".into()],
                destination: Some(DESTINATION.into()),
                delivery_mode: ccsd_core::policy::DeliveryMode::CcsdProxy as u8,
                job_deadline: None,
            },
        )
    })
}

fn outcome_of(r: &AuditRecord) -> String {
    format!(
        "action {} principal {} outcome {}",
        r.action, r.principal_uid, r.outcome
    )
}

#[test]
#[ignore = "needs root and four real Unix accounts (disposable host)"]
fn separate_accounts_a_workload_uid_is_refused_and_audited_and_reads_no_key_file() {
    let a = accounts();
    let (admin, broker, work_a, work_b) = (a.admin, a.broker, a.work_a, a.work_b);
    let host = Host::start(a, admin, &[admin, broker, work_a, work_b]);
    // The administrator applies the policy: workload A may use PATH. Workload B and the broker are named nowhere.
    let applied = host.apply_policy(admin, 1, &[work_a]);
    assert!(applied.status.success(), "{}", text(&applied));

    // Files and owners. The administrator owns every key file, and no other account can open or list one.
    for f in key_files(&host) {
        // The vault exists once a secret is stored. Store one first.
        if f.ends_with("vault.db") && !f.exists() {
            let stored = host.ctl(
                admin,
                &[
                    "vault",
                    "import",
                    "--path",
                    PATH,
                    "--owner-uid",
                    &work_a.to_string(),
                    "--tier",
                    "1",
                    "--provider",
                    "melt-pg",
                ],
                b"SYNTHETIC-SEPARATE-ACCOUNTS-PASSWORD\n",
            );
            assert!(stored.status.success(), "{}", text(&stored));
        }
    }
    for f in key_files(&host) {
        let m = std::fs::symlink_metadata(&f).unwrap();
        assert_eq!(m.uid(), admin, "{f:?} is not the administrator's");
        assert_eq!(m.mode() & 0o077, 0, "{f:?} mode {:o}", m.mode());
        assert!(
            can_read(admin, &f),
            "{f:?}: the administrator cannot read it"
        );
        for (who, uid) in [
            ("workload A", work_a),
            ("workload B", work_b),
            ("the broker", broker),
        ] {
            assert!(!can_read(uid, &f), "{who} (UID {uid}) read {f:?}");
        }
    }
    for dir in [
        host.store(),
        host.store().join("s"),
        host.store().join("s/kek"),
    ] {
        let m = std::fs::metadata(&dir).unwrap();
        assert_eq!((m.uid(), m.mode() & 0o077), (admin, 0), "{dir:?}");
        for uid in [work_a, work_b, broker] {
            assert!(!can_list(uid, &dir), "UID {uid} listed {dir:?}");
        }
    }

    // A taken-over workload: A, which policy names. It asks for a policy change, a replaced secret, and a session on a
    // path its policy does not name. B and the broker ask for the one A has.
    let before = host.audit().len();
    let evil = host.base.path().join("evil.json");
    std::fs::write(&evil, policy_json(&host.store_id, 2, &[work_a, work_b])).unwrap();
    std::fs::set_permissions(&evil, std::fs::Permissions::from_mode(0o644)).unwrap();
    let change = host.ctl(work_a, &["policy", "apply", evil.to_str().unwrap()], b"");
    assert_eq!(change.status.code(), Some(1), "{}", text(&change));
    assert!(
        text(&change).contains("not an administrator"),
        "{}",
        text(&change)
    );
    let replace = host.ctl(
        work_a,
        &[
            "vault",
            "import",
            "--path",
            PATH,
            "--owner-uid",
            &work_a.to_string(),
            "--tier",
            "1",
            "--provider",
            "melt-pg",
            "--replace",
        ],
        b"replaced\n",
    );
    assert_eq!(replace.status.code(), Some(1), "{}", text(&replace));
    let outside = prepare(&host.socket, work_a, OTHER_PATH, 1);
    assert!(
        matches!(&outside, Message::RuntimeRefused { reason, .. } if reason.contains("NoApplicableAllow")),
        "{outside:?}"
    );
    for uid in [work_b, broker] {
        let theirs = prepare(&host.socket, uid, PATH, 2);
        assert!(
            matches!(&theirs, Message::RuntimeRefused { reason, .. } if reason.contains("NoApplicableAllow")),
            "UID {uid}: {theirs:?}"
        );
    }
    // The policy is still epoch 1: nothing the workload asked for took effect.
    let again = host.apply_policy(admin, 2, &[work_a]);
    assert!(again.status.success(), "{}", text(&again));
    let records = host.stop();
    let new = &records[before..];
    let refused_by = |uid: u32, action: AuditAction| {
        new.iter().any(|r| {
            r.principal_uid == uid && r.action == action as u8 && r.outcome != OUTCOME_ALLOWED
        })
    };
    assert!(
        refused_by(work_a, AuditAction::PolicyApply),
        "{:#?}",
        new.iter().map(outcome_of).collect::<Vec<_>>()
    );
    assert!(
        refused_by(work_a, AuditAction::VaultImport),
        "{:#?}",
        new.iter().map(outcome_of).collect::<Vec<_>>()
    );
    assert!(refused_by(work_a, AuditAction::SessionPrepare));
    assert!(refused_by(work_b, AuditAction::SessionPrepare));
    assert!(refused_by(broker, AuditAction::SessionPrepare));
    // No allowed policy change or import in the window came from a workload or the broker.
    assert!(!new
        .iter()
        .any(|r| [work_a, work_b, broker].contains(&r.principal_uid)
            && r.outcome == OUTCOME_ALLOWED
            && [
                AuditAction::PolicyApply as u8,
                AuditAction::VaultImport as u8
            ]
            .contains(&r.action)));
}

/// The UID of the process `pid`, from /proc.
fn uid_of_pid(pid: u32) -> Option<u32> {
    std::fs::metadata(format!("/proc/{pid}"))
        .ok()
        .map(|m| m.uid())
}

/// Every live process: (pid, owner UID, command line).
fn processes() -> Vec<(u32, u32, String)> {
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let cmd = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let cmd = String::from_utf8_lossy(&cmd).replace('\0', " ");
        if let Some(uid) = uid_of_pid(pid) {
            out.push((pid, uid, cmd.trim().to_string()));
        }
    }
    out
}

#[test]
#[ignore = "needs root and four real Unix accounts (disposable host)"]
fn separate_accounts_a_broker_under_its_own_uid_is_kept_past_60_seconds() {
    let a = accounts();
    let (admin, broker, work_a, work_b) = (a.admin, a.broker, a.work_a, a.work_b);
    let host = Host::start(a, admin, &[admin, broker, work_a, work_b]);
    let applied = host.apply_policy(admin, 1, &[work_a]);
    assert!(applied.status.success(), "{}", text(&applied));
    // The broker's socket directory is its own. Workload A may enter it, since A connects to the broker.
    let endpoint = host.base.path().join("pg");
    std::fs::create_dir(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o755)).unwrap();
    chown(&endpoint, broker);

    // The administrator runs `session keep` with the two capabilities that start a process as another account.
    let mut keep = Command::new("setpriv");
    keep.args([
        &format!("--reuid={admin}"),
        &format!("--regid={}", gid_of(admin).unwrap()),
        "--clear-groups",
        "--inh-caps=+setuid,+setgid",
        "--ambient-caps=+setuid,+setgid",
        "--",
        (&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak()),
    ])
    .arg("--socket")
    .arg(&host.socket)
    .args([
        "session",
        "keep",
        "--workload",
        "app",
        "--uid",
        &work_a.to_string(),
    ])
    .args(["--run-as", &broker.to_string()])
    .args([
        "--path",
        PATH,
        "--destination",
        DESTINATION,
        "--scope",
        "connect",
        "--digest",
        DIGEST,
    ])
    .arg("--")
    .arg(
        &*std::env::var("CARGO_BIN_EXE_ccsd-pg-broker")
            .unwrap()
            .leak(),
    )
    .args(["--core-socket", host.socket.to_str().unwrap()])
    .args(["--broker-uid", &broker.to_string()])
    .args([
        "--socket-dir",
        endpoint.to_str().unwrap(),
        "--socket-number",
        "6571",
    ])
    .args([
        "--upstream",
        "127.0.0.1:1",
        "--path",
        PATH,
        "--database",
        "postgres",
    ])
    .args(["--role", "app", "--scope", "connect"]);
    let mut keeper = keep
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start session keep");
    let log = Arc::new(Mutex::new(String::new()));
    let mut reader = BufReader::new(keeper.stderr.take().unwrap());
    let sink = Arc::clone(&log);
    std::thread::spawn(move || {
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            sink.lock().unwrap().push_str(&line);
            line.clear();
        }
    });
    let started = Instant::now();
    while !log.lock().unwrap().contains("renewed session") {
        assert!(
            started.elapsed() < Duration::from_secs(90) && keeper.try_wait().unwrap().is_none(),
            "session keep did not renew: {}",
            log.lock().unwrap()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    // The shape of the host: who runs what.
    let procs = processes();
    // Matched on the program itself (the first word), since the keeper's own command line names the broker.
    let who = |program: &str| -> Vec<u32> {
        procs
            .iter()
            .filter(|(_, _, c)| c.split(' ').next() == Some(program))
            .map(|(_, u, _)| *u)
            .collect()
    };
    assert_eq!(
        who(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak()),
        [admin],
        "{procs:?}"
    );
    assert_eq!(
        who(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak()),
        [admin],
        "{procs:?}"
    );
    assert_eq!(
        who(&*std::env::var("CARGO_BIN_EXE_ccsd-pg-broker")
            .unwrap()
            .leak()),
        [broker],
        "{procs:?}"
    );
    // The broker holds nothing of the administrator's: no supplementary group and no capability, and it cannot gain
    // one (`no_new_privs`). The kernel's own answer, from /proc.
    let broker_pid = procs
        .iter()
        .find(|(_, _, c)| {
            c.split(' ').next()
                == Some(
                    &*std::env::var("CARGO_BIN_EXE_ccsd-pg-broker")
                        .unwrap()
                        .leak(),
                )
        })
        .unwrap()
        .0;
    let status = std::fs::read_to_string(format!("/proc/{broker_pid}/status")).unwrap();
    let field = |name: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(name))
            .unwrap_or_else(|| panic!("no {name} in {status}"))
            .trim()
            .to_string()
    };
    assert_eq!(field("Groups:"), "", "{status}");
    for cap in ["CapInh:", "CapPrm:", "CapEff:", "CapAmb:"] {
        assert_eq!(field(cap), "0000000000000000", "{cap} {status}");
    }
    assert_eq!(field("NoNewPrivs:"), "1", "{status}");
    let uids: Vec<u32> = field("Uid:")
        .split_whitespace()
        .map(|u| u.parse().unwrap())
        .collect();
    assert_eq!(uids, [broker; 4], "{status}");
    // The administrator's UID runs no workload: its processes are CCSD and the keeper, and nothing else.
    let admin_runs: Vec<&String> = procs
        .iter()
        .filter(|(_, u, _)| *u == admin)
        .map(|(_, _, c)| c)
        .collect();
    assert!(
        admin_runs
            .iter()
            .all(|c| c.contains("ccsd --socket") || c.contains("ccsd-ctl --socket")),
        "the administrator's account runs more than CCSD and its keeper: {admin_runs:?}"
    );
    assert!(!procs.iter().any(|(_, u, _)| *u == work_a || *u == work_b));

    // 130 seconds after the first renewal, which is past two sessions' worth, the one session is alive.
    std::thread::sleep(Duration::from_secs(130));
    assert!(
        keeper.try_wait().unwrap().is_none(),
        "session keep ended: {}",
        log.lock().unwrap()
    );
    let l = log.lock().unwrap().clone();
    assert_eq!(
        l.matches("bound a ").count(),
        1,
        "the session was bound again:\n{l}"
    );
    assert!(!l.contains("replaced the session"), "{l}");
    // SAFETY: kill on the pid of our own child.
    unsafe { libc::kill(keeper.id() as i32, libc::SIGTERM) };
    let _ = keeper.wait();
    let records = host.stop();
    let renews: Vec<&AuditRecord> = records
        .iter()
        .filter(|r| r.action == AuditAction::SessionRenew as u8)
        .collect();
    assert!(renews.len() >= 6, "{} renewals: {l}", renews.len());
    // Every renewal was the administrator's, and core allowed every one.
    assert!(
        renews
            .iter()
            .all(|r| r.principal_uid == admin && r.outcome == OUTCOME_ALLOWED),
        "{:?}",
        renews.iter().map(|r| outcome_of(r)).collect::<Vec<_>>()
    );
    // The session is the workload's: the bind is recorded under A (its principal) and under the administrator.
    assert!(records
        .iter()
        .any(|r| r.action == AuditAction::SessionBind as u8 && r.principal_uid == work_a));
    assert!(records
        .iter()
        .any(|r| r.action == AuditAction::SessionBind as u8 && r.principal_uid == admin));
    let _ = work_b;
    println!("session keep log:\n{l}");
}

#[test]
#[ignore = "needs root and four real Unix accounts (disposable host)"]
fn defeat_run_separate_accounts_with_the_workload_on_the_administrators_uid() {
    let a = accounts();
    let (broker, work_a) = (a.broker, a.work_a);
    // The one-account model: the workload's UID is CCSD's administrator, and owns the store.
    let host = Host::start(a, work_a, &[work_a, broker]);
    let applied = host.apply_policy(work_a, 1, &[work_a]);
    assert!(applied.status.success(), "{}", text(&applied));
    // The taken-over workload changes the policy to name another path, and the change takes effect.
    let widen = host.apply_policy(work_a, 2, &[work_a, broker]);
    assert!(
        widen.status.success(),
        "a policy change from the administrator's UID: {}",
        text(&widen)
    );
    // It replaces a stored secret.
    let first = host.ctl(
        work_a,
        &[
            "vault",
            "import",
            "--path",
            PATH,
            "--owner-uid",
            &work_a.to_string(),
            "--tier",
            "1",
            "--provider",
            "melt-pg",
        ],
        b"first\n",
    );
    assert!(first.status.success(), "{}", text(&first));
    let replaced = host.ctl(
        work_a,
        &[
            "vault",
            "import",
            "--path",
            PATH,
            "--owner-uid",
            &work_a.to_string(),
            "--tier",
            "1",
            "--provider",
            "melt-pg",
            "--replace",
        ],
        b"replaced\n",
    );
    assert!(
        replaced.status.success(),
        "a replaced secret from the administrator's UID: {}",
        text(&replaced)
    );
    // And it reads every key file the separate-accounts test shows closed.
    for f in key_files(&host) {
        assert!(
            can_read(work_a, &f),
            "{f:?}: the workload on the administrator's UID cannot read it"
        );
    }
    let records = host.stop();
    assert!(records.iter().any(|r| r.principal_uid == work_a
        && r.action == AuditAction::PolicyApply as u8
        && r.outcome == OUTCOME_ALLOWED));
    let _ = now();
}
