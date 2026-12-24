//! A hardened CCSD start that passes all ten install controls, on a host whose root owns `melt` (feature
//! `ccsd-hardened-start-passes-every-control`, ccsd ADR 0030). Advisory, and never run in CI: it needs root and two
//! service users.
//!
//! REAL: the plan's own command lines, run by the container's root. The one `melt` file in every part: core, the seal
//! service, the checkpoint store, the audit sink, the audit verifier and the audit shipper that core starts. Two Unix
//! users. The mounts, the limits and the installed `fastenv-ns`.
//!
//! NOT COVERED: a store on a disk, a separate machine or kernel for any service, a seal that is not local, and
//! `melt init-host`. One container is not proof that CCSD is hardened.
//!
//! WHAT THE SERVICES NEED comes from the plan's own text (feature `ccsd-install-plan-prints-every-service-step`): their
//! socket directory, core's group, the words of core's start line and the shipper file's field. The plan prints the lines
//! that open the checkpoint store's socket and core's as comments, because they work only after a bind. The test takes
//! them from there and runs them as root.
//!
//! The tests are `#[ignore]` and are declared in `ci/not-run-in-ci.tsv`. `cred_hardened_install_hand_run.sh` starts the
//! throwaway container and runs them as its root on one thread. They change users and `/usr/local/bin/melt`, so they
//! refuse to run without the variable the driver sets.
//!
//! Defeat runs, by hand: make `root_program` in `ccsd/crates/core/src/install.rs` accept a file of the core user, and
//! `a_melt_that_core_owns_...` fails. Make the plan leave out its `usermod` line, or the `chmod` line of core's
//! socket, and `a_hardened_core_serves_an_import_...` fails. Start the container with a core limit above 0, and the ten `met` lines fail.

use std::fs::Permissions;
use std::io::Write;
use std::os::unix::fs::{chown, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use ccsd_protocol::audit_wire::{AuditStatusWire, TRUST_RECEIPTS};
use ccsd_protocol::{read_frame, write_frame, Frame, Message};

const MELT: &str = "/usr/local/bin/melt";
/// The nosuid, nodev, noexec mount, and the one without noexec.
const GOOD: &str = "/srv/ccsd";
const EXEC: &str = "/srv/ccsd-exec";
/// The services' socket directory, which the plan makes. Every test uses it.
const RUN: &str = "/w/run";

const ALL_MET: &str = "core-service-uids: met
store-dir-owner-mode: met
socket-dir-owner-mode: met
socket-file-mode: met
memory-locking: met
core-dumps-disabled: met
no-capabilities: met
restricted-mounts: met
no-writable-executables: met
egress-launcher: met
";

/// Ed25519 seeds and their public keys: tests 1 and 2 of RFC 8032, section 7.1.
const RECEIPT_SEED: &str = "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
const RECEIPT_KEY: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
const PUBLISHER_SEED: &str = "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb";
const PUBLISHER_KEY: &str = "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c";
const CHECKPOINT_SEED: &str = "0909090909090909090909090909090909090909090909090909090909090909";
const RECEIPT_KEY_ID: &str = "04040404040404040404040404040404";

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// Runs an operator's command as the container's root. It must succeed.
fn root(program: &str, args: &[&str]) -> String {
    let o = Command::new(program).args(args).output().unwrap();
    assert_eq!(o.status.code(), Some(0), "{program} {args:?}: {}", text(&o));
    String::from_utf8(o.stdout).unwrap()
}

/// A user the plan made. Its group has its name.
#[derive(Clone, Copy)]
struct Account {
    uid: u32,
    gid: u32,
}

impl Account {
    fn of(name: &str) -> Account {
        let id = |flag| root("id", &[flag, name]).trim().parse().unwrap();
        Account {
            uid: id("-u"),
            gid: id("-g"),
        }
    }

    /// `melt ARGS` as this user, with the groups of the user database and no capability it could hold or gain.
    fn melt(self, args: &[String]) -> Command {
        let mut cmd = Command::new("setpriv");
        cmd.args(["--reuid", &self.uid.to_string()])
            .args(["--regid", &self.gid.to_string()])
            .arg("--init-groups")
            .args(["--inh-caps=-all", "--ambient-caps=-all"])
            .args(["--bounding-set=-all", "--no-new-privs", MELT])
            .args(args)
            .current_dir("/")
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .stdin(Stdio::null());
        cmd
    }

    /// Makes a directory of this user.
    fn dir(self, path: &Path, gid: u32, mode: u32) {
        std::fs::create_dir(path).unwrap();
        self.give(path, gid, mode);
    }

    /// Makes a 0600 file of this user.
    fn file(self, path: &Path, contents: &str) {
        std::fs::write(path, contents).unwrap();
        self.give(path, self.gid, 0o600);
    }

    fn give(self, path: &Path, gid: u32, mode: u32) {
        chown(path, Some(self.uid), Some(gid)).unwrap();
        std::fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
    }
}

fn words(line: &str) -> Vec<String> {
    line.split_whitespace().map(String::from).collect()
}

/// A store directory and the path of core's socket.
#[derive(Clone)]
struct Place {
    store: PathBuf,
    socket: PathBuf,
}

/// The host after root ran the plan.
struct Host {
    core: Account,
    service: Account,
    planned: Place,
    /// What the plan printed, with the service user's UID in place of `<uid of ccsd-svc>`.
    plan: String,
}

/// Copies `melt` and runs the plan's lines, once for all tests.
fn host() -> &'static Host {
    static HOST: OnceLock<Host> = OnceLock::new();
    HOST.get_or_init(|| {
        assert_eq!(
            std::env::var("CRED_HARDENED_CONTAINER").as_deref(),
            Ok("1"),
            "this changes users and {MELT}: run it with cred_hardened_install_hand_run.sh"
        );
        let planned = Place {
            store: format!("{GOOD}/store").into(),
            socket: format!("{GOOD}/sock/core.sock").into(),
        };
        // Another owner and a mode that is too open, so the plan's own lines are what put them right.
        let built = &*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak();
        root(
            "install",
            &["-o", "1234", "-g", "1234", "-m", "0775", built, MELT],
        );
        let plan = root(
            MELT,
            &[
                "cred",
                "ctl",
                "install",
                "plan",
                "--core-user",
                "ccsd",
                "--service-user",
                "ccsd-svc",
                "--store-dir",
                planned.store.to_str().unwrap(),
                "--socket",
                planned.socket.to_str().unwrap(),
                "--ccsd",
                MELT,
                "--ccsd-arg",
                "cred",
                "--ccsd-arg",
                "core",
                "--audit-shipper-bin",
                MELT,
                "--ctl",
                MELT,
                "--ctl-arg",
                "cred",
                "--ctl-arg",
                "ctl",
                "--seal-socket",
                &format!("{RUN}/seal.sock"),
                "--audit-sink-socket",
                &format!("{RUN}/sink.sock"),
                "--audit-verifier-socket",
                &format!("{RUN}/verifier.sock"),
                "--checkpoint-socket",
                &format!("{RUN}/checkpoint.sock"),
                "--audit-shipper-arg",
                "cred",
                "--audit-shipper-arg",
                "audit-shipper",
            ],
        );
        let lines = plan
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'));
        for line in lines {
            root("sh", &["-ec", line]);
            println!("plan line, exit 0: {line}");
        }
        let service = Account::of("ccsd-svc");
        Host {
            core: Account::of("ccsd"),
            service,
            planned,
            plan: plan.replace("<uid of ccsd-svc>", &service.uid.to_string()),
        }
    })
}

impl Host {
    /// Another store and socket directory, made as the plan makes them, with the store on `mount`.
    fn place(&self, name: &str, mount: &str) -> Place {
        let (store, sock) = (
            Path::new(mount).join(format!("{name}-store")),
            Path::new(GOOD).join(format!("{name}-sock")),
        );
        self.core.dir(&store, self.core.gid, 0o700);
        self.core.dir(&sock, self.core.gid, 0o755);
        Place {
            store,
            socket: sock.join("core.sock"),
        }
    }

    /// The plan's comment lines under `heading`, without their `#`.
    fn printed(&self, heading: &str) -> Vec<&str> {
        let mut lines = self.plan.lines().skip_while(|l| !l.starts_with(heading));
        assert!(lines.next().is_some(), "no {heading:?}: {}", self.plan);
        let found: Vec<&str> = lines.map_while(|l| l.strip_prefix("#   ")).collect();
        assert!(
            !found.is_empty(),
            "no line under {heading:?}: {}",
            self.plan
        );
        found
    }

    /// Runs the plan's comment lines under `heading` as the operator, after the bind they wait for.
    fn run_printed(&self, heading: &str) {
        for line in self.printed(heading) {
            root("sh", &["-ec", line]);
            println!("plan comment line, exit 0: {line}");
        }
    }

    /// The words the plan's start line has after its socket: what the services need of core.
    fn start_words(&self) -> &str {
        let line = after(&self.plan, "ExecStart=");
        after(
            line,
            &format!(" --socket {} ", self.planned.socket.display()),
        )
    }

    fn check(&self, p: &Place) -> Output {
        self.core.melt(&words(&format!(
            "cred ctl install check --service-uid {} --store-dir {} --socket {} --audit-shipper-bin {MELT}",
            self.service.uid,
            p.store.display(),
            p.socket.display()
        )))
        .output()
        .unwrap()
    }

    /// The check and the start both name the one broken control, and the start makes nothing.
    fn refused(&self, name: &str, p: &Place, control: &str, why: &str) {
        let o = self.check(p);
        println!("{}", text(&o));
        assert_eq!(o.status.code(), Some(1), "{}", text(&o));
        let failed = format!("{control}: FAILED: {why}\n");
        let want = ALL_MET.replace(&format!("{control}: met\n"), &failed);
        assert_eq!(String::from_utf8_lossy(&o.stdout), want);

        let services = Services::start(self, name);
        let mut core = services.core(self, p);
        let status = core.exit_within(Duration::from_secs(60));
        let log = core.log();
        assert_eq!(status, Some(2), "{log}");
        let named = format!("aborted, 1 control(s) not met (it never falls back to development): {control}: {why}\n");
        assert!(log.contains(&named), "{log}");
        for d in [&p.store, p.socket.parent().unwrap()] {
            let made: Vec<_> = std::fs::read_dir(d).unwrap().collect();
            assert!(made.is_empty(), "{made:?}");
        }
    }
}

/// A running `melt`, with its output in a file. It is killed, and its output printed, when this is dropped.
struct Process {
    name: &'static str,
    child: Child,
    log: PathBuf,
}

impl Process {
    fn start(name: &'static str, dir: &Path, mut cmd: Command) -> Process {
        let log = dir.join(format!("{name}.log"));
        let out = std::fs::File::create(&log).unwrap();
        cmd.stdout(out.try_clone().unwrap()).stderr(out);
        Process {
            name,
            child: cmd.spawn().unwrap(),
            log,
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap()
    }

    /// Waits for the line that starts with `ready`, and returns the output.
    fn ready(&mut self, ready: &str) -> String {
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            let log = self.log();
            if log.lines().any(|l| l.starts_with(ready)) {
                return log;
            }
            let ended = self.child.try_wait().unwrap();
            assert!(ended.is_none(), "{} ended, {ended:?}: {log}", self.name);
            assert!(Instant::now() < end, "{} is not ready: {log}", self.name);
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn exit_within(&mut self, limit: Duration) -> Option<i32> {
        let end = Instant::now() + limit;
        while Instant::now() < end {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        println!("---- {}\n{}----", self.name, self.log());
    }
}

/// The rest of `line` that starts with `start`, in `log`.
fn after<'a>(log: &'a str, start: &str) -> &'a str {
    log.lines()
        .find_map(|l| l.split_once(start))
        .unwrap_or_else(|| panic!("no {start:?}: {log}"))
        .1
}

/// The four services, all as the service user. Core's group reaches their sockets.
struct Services {
    dir: PathBuf,
    seal_key: String,
    checkpoint_key: String,
    _running: [Process; 4],
}

impl Services {
    /// `/w/NAME` holds the logs, `core/` (core's own files) and `svc/` (the service user's own files).
    fn start(h: &Host, name: &str) -> Services {
        let dir = Path::new("/w").join(name);
        let (core, svc) = (h.core, h.service);
        std::fs::create_dir(&dir).unwrap();
        let own = dir.join("svc");
        svc.dir(&own, svc.gid, 0o700);
        for d in ["seal", "sink", "head"] {
            svc.dir(&own.join(d), svc.gid, 0o700);
        }
        svc.file(&own.join("checkpoint.seed"), CHECKPOINT_SEED);
        svc.file(&own.join("receipt.seed"), RECEIPT_SEED);
        let conf = dir.join("core");
        core.dir(&conf, core.gid, 0o700);
        core.file(&conf.join("publisher.seed"), PUBLISHER_SEED);
        let field = h
            .printed("# The --audit-shipper file needs this field:")
            .join(",");
        core.file(
            &conf.join("shipper.json"),
            &format!(
                r#"{{"uid":{},"sink_socket":"{RUN}/sink.sock","verifier_socket":"{RUN}/verifier.sock",{field}}}"#,
                core.uid
            ),
        );

        let start = |role: &'static str, args: String| {
            let mut all = words(&format!("cred {role}"));
            all.extend(words(&args));
            Process::start(role, &dir, svc.melt(&all))
        };
        let (o, r) = (own.display(), RUN);
        let mut seal = start(
            "seal-service",
            format!(
                "--dir {o}/seal --socket {r}/seal.sock --allow-uid {} --socket-gid {}",
                core.uid, core.gid
            ),
        );
        let seal_key = after(
            &seal.ready("ccsd-seal-service: listening on"),
            "public key ",
        )
        .to_string();
        let mut sink = start(
            "audit-sink",
            format!(
                "--dir {o}/sink --socket {r}/sink.sock --socket-gid {}",
                core.gid
            ),
        );
        sink.ready("ready");
        let mut checkpoint = start(
            "checkpoint-store",
            format!(
                "--hardened --sink {r}/sink.sock --head-dir {o}/head --seed-file {o}/checkpoint.seed \
                 --socket {r}/checkpoint.sock --core-uid {} --publisher-key {PUBLISHER_KEY}",
                core.uid
            ),
        );
        let checkpoint_key = after(&checkpoint.ready("ready"), "key ").to_string();
        h.run_printed("# Run as root each time the checkpoint store has bound its socket:");
        // It reads the audit keys from core's socket, which the start of core makes.
        let mut verifier = start(
            "audit-verifier",
            format!(
                "--serve {r}/verifier.sock --sink {r}/sink.sock --seed-file {o}/receipt.seed --key-id {RECEIPT_KEY_ID} \
                 --core-socket {} --core-uid {} --socket-gid {} --allow-uid {}",
                h.planned.socket.display(), core.uid, core.gid, core.uid
            ),
        );
        verifier.ready("ready");
        Services {
            seal_key,
            checkpoint_key,
            _running: [seal, sink, checkpoint, verifier],
            dir,
        }
    }

    /// `melt cred core --profile hardened --create-store` as core's user, with every service named.
    fn core(&self, h: &Host, p: &Place) -> Process {
        let (core, svc, d) = (h.core.uid, h.service.uid, self.dir.display());
        let args = words(&format!(
            "cred core --profile hardened --create-store --store {} --socket {} --service-uid {svc} \
             --allow-uid {core} --admin {core} \
             --seal-service {RUN}/seal.sock --seal-service-key {} \
             --checkpoint-socket {RUN}/checkpoint.sock --checkpoint-key {} \
             --checkpoint-publisher-seed-file {d}/core/publisher.seed --checkpoint-hardened \
             --receipt-issuer-key {RECEIPT_KEY_ID}:{RECEIPT_KEY} --audit-shipper {d}/core/shipper.json {}",
            p.store.display(),
            p.socket.display(),
            self.seal_key,
            self.checkpoint_key,
            h.start_words(),
        ));
        Process::start("core", &self.dir, h.core.melt(&args))
    }
}

/// Core's audit status, asked as `who`. Core reads the UID of the thread that connects, so only a thread of its own
/// changes user. The raw system calls change that one thread, which libc's functions of the same names do not.
fn audit_status(socket: &Path, who: Account) -> AuditStatusWire {
    let socket = socket.to_path_buf();
    let ask = move || {
        // SAFETY: the calls take numbers and a null pointer with length 0, and change this thread's credentials only.
        let changed = unsafe {
            libc::syscall(libc::SYS_setgroups, 0, std::ptr::null::<u32>()) == 0
                && libc::syscall(libc::SYS_setresgid, who.gid, who.gid, who.gid) == 0
                && libc::syscall(libc::SYS_setresuid, who.uid, who.uid, who.uid) == 0
        };
        assert!(changed, "{}", std::io::Error::last_os_error());
        let mut s = UnixStream::connect(socket).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let ask = Frame {
            request_id: [7; 16],
            message: Message::AuditStatusRequest,
        };
        write_frame(&mut s, &ask).unwrap();
        match read_frame(&mut s).unwrap().message {
            Message::AuditStatus { status } => status,
            other => panic!("audit status: {other:?}"),
        }
    };
    std::thread::spawn(ask).join().unwrap()
}

/// The value of `name` in `/proc/PID/status`.
fn status_of(pid: u32, name: &str) -> String {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let line = status.lines().find_map(|l| l.strip_prefix(name)).unwrap();
    println!("core {name}{line}");
    line.trim_start_matches(':').trim().to_string()
}

#[test]
#[ignore = "needs root and two service users in a disposable container (a hand run)"]
fn the_plans_lines_make_the_users_the_directories_and_a_root_owned_melt() {
    let h = host();
    assert!(h.core.uid != 0 && h.service.uid != 0 && h.core.uid != h.service.uid);
    let sock_dir = h.planned.socket.parent().unwrap();
    for (path, uid, mode) in [
        (h.planned.store.as_path(), h.core.uid, 0o700),
        (sock_dir, h.core.uid, 0o755),
        (Path::new(MELT), 0, 0o755),
    ] {
        let m = std::fs::metadata(path).unwrap();
        assert_eq!(
            (m.uid(), m.mode() & 0o7777),
            (uid, mode),
            "{}",
            path.display()
        );
    }
}

#[test]
#[ignore = "needs root and two service users in a disposable container (a hand run)"]
fn install_check_as_core_meets_all_ten_controls() {
    let h = host();
    let o = h.check(&h.planned);
    println!("{}", text(&o));
    assert_eq!(String::from_utf8_lossy(&o.stdout), ALL_MET, "{}", text(&o));
    assert_eq!(o.status.code(), Some(0));
}

#[test]
#[ignore = "needs root and two service users in a disposable container (a hand run)"]
fn check_program_is_met_for_the_service_user() {
    let h = host();
    let o = h
        .service
        .melt(&words("cred ctl install check-program"))
        .output()
        .unwrap();
    println!("{}", text(&o));
    assert_eq!(
        String::from_utf8_lossy(&o.stdout),
        "no-writable-executables: met\n"
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
}

#[test]
#[ignore = "needs root and two service users in a disposable container (a hand run)"]
fn a_hardened_core_serves_an_import_publishes_a_checkpoint_and_gets_a_receipt() {
    let h = host();
    let services = Services::start(h, "serving");
    let mut core = services.core(h, &h.planned);
    let log = core.ready("ccsd: listening on");
    assert!(!log.contains("hardened startup aborted"), "{log}");
    let pid = core.child.id();
    let uids = status_of(pid, "Uid");
    assert_eq!(words(&uids), vec![h.core.uid.to_string(); 4]);
    for set in ["CapPrm", "CapEff"] {
        assert_eq!(
            u64::from_str_radix(&status_of(pid, set), 16),
            Ok(0),
            "{set}"
        );
    }
    h.run_printed("# Run as root each time core listens.");

    let store_id = after(&log, "with store id ").to_string();
    let head = services
        .dir
        .join(format!("svc/head/checkpoint.head.{store_id}"));
    assert!(!head.exists(), "a checkpoint before the import");
    let before = audit_status(&h.planned.socket, h.core).head;

    let import = format!(
        "cred ctl --socket {} vault import --path /db/one --owner-uid {} --tier 1 --provider prov-a",
        h.planned.socket.display(),
        h.core.uid
    );
    let mut ctl = h
        .core
        .melt(&words(&import))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    ctl.stdin
        .take()
        .unwrap()
        .write_all(b"SYNTHETIC-hardened-start\n")
        .unwrap();
    let o = ctl.wait_with_output().unwrap();
    println!("{}", text(&o));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    let imported = Instant::now();

    let checkpoint = std::fs::read_to_string(&head).unwrap();
    println!("checkpoint of store {store_id}: {checkpoint}");
    let seq: u64 = checkpoint.split(' ').next().unwrap().parse().unwrap();
    assert!(seq > 0, "{checkpoint}");

    loop {
        let s = audit_status(&h.planned.socket, h.core);
        assert_eq!(s.trust, TRUST_RECEIPTS, "{s:?}");
        assert!(s.head > before, "the import made no record: {s:?}");
        if s.acknowledged == s.head {
            println!(
                "audit status {:?} after the import: {s:?}",
                imported.elapsed()
            );
            break;
        }
        assert!(
            imported.elapsed() < Duration::from_secs(60),
            "no receipt: {s:?}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    let log = core.log();
    assert!(!log.contains("hardened startup aborted"), "{log}");
}

/// Gives `melt` back to root when the test ends, so the other tests see the planned host.
struct RootOwnsMelt;

impl Drop for RootOwnsMelt {
    fn drop(&mut self) {
        let _ = chown(MELT, Some(0), Some(0));
    }
}

#[test]
#[ignore = "needs root and two service users in a disposable container (a hand run)"]
fn a_melt_that_core_owns_fails_the_check_and_the_start_and_makes_nothing() {
    let h = host();
    let p = h.place("owner", GOOD);
    let _back = RootOwnsMelt;
    chown(MELT, Some(h.core.uid), Some(h.core.gid)).unwrap();
    let why = format!(
        "{MELT} is owned by uid {}, it must belong to root",
        h.core.uid
    );
    h.refused("owner", &p, "no-writable-executables", &why);
}

#[test]
#[ignore = "needs root and two service users in a disposable container (a hand run)"]
fn a_store_on_a_mount_without_noexec_fails_the_check_and_the_start_and_makes_nothing() {
    let h = host();
    let p = h.place("mount", EXEC);
    let why = format!("the mount holding {} lacks noexec", p.store.display());
    h.refused("mount", &p, "restricted-mounts", &why);
}
