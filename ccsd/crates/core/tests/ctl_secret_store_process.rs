//! `ccsd-ctl secret store` against the shipped `ccsd` (feature
//! `ccsd-ctl-secret-store-from-stdin`, ADR 0012 "Store").
//!
//! Both commands are child processes with an empty environment, and the value
//! reaches `ccsd-ctl` only through its standard input, a pipe or a real
//! pseudo-terminal. Every value here is
//! synthetic and holds the word in [`MARKERS`], and no failure message shows a
//! value or an output that was found to hold one.
//!
//! - `a_piped_multi_line_secret_is_stored_and_released_byte_for_byte`: three
//!   lines in, the same bytes without the final newline out of
//!   `SecretRelease`, and the value in no output and no store file.
//! - `defeat_run_without_admin_the_piped_secret_is_refused_and_nothing_is_stored`:
//!   the same store against a `ccsd` started without `--admin` for this UID.
//!   The vault and the policy are made first by a start that names it, because
//!   a store with no vault cannot answer `unknown secret`.
//! - `refusals_name_the_fault_and_never_the_value`: an empty input, 65537
//!   bytes, a NUL byte, a value as an argument and a path that holds a broker
//!   entry. 65536 bytes are then stored and released.
//!
//! At a pseudo-terminal, where the value is everything typed up to Ctrl-D:
//!
//! - `a_three_line_secret_typed_at_a_terminal_up_to_ctrl_d_is_released_byte_for_byte`:
//!   nothing is stored before Ctrl-D, and nothing is echoed.
//! - `a_65536_byte_line_typed_at_a_terminal_is_stored_whole`: no line is cut
//!   at the 4095 bytes of line mode.
//! - `a_refused_terminal_input_stores_nothing_and_leaves_nothing_for_the_shell`,
//!   `an_interrupted_terminal_input_stores_nothing_and_leaves_nothing_for_the_shell`
//!   and `a_dropped_terminal_stores_nothing`: the previous version is still
//!   released. While the terminal exists, no input is left queued on it and
//!   its settings are as before. A dropped terminal has neither to look at.
//!
//! Honest scope: the daemon, the operator and the owner are one host UID. The
//! operator is this test writing to the controlling end, not a person or an
//! SSH connection.
//!
//! How these tests meet time:
//!
//! * A test learns that the command read what was typed by asking the
//!   terminal, not by waiting a set time.
//! * Where a test must type, signal or drop the terminal within the half second
//!   of silence the command waits for, it times that. An attempt that was too
//!   slow asserts nothing about the command's answer and is run again
//!   ([`until_in_time`]).
//! * Some steps pause first, so that a command which wrongly stopped waiting
//!   has restored the terminal or stored, and the next step shows it: more
//!   input after an interrupt, a signal or a Ctrl-D, and a terminal dropped
//!   after a Ctrl-D. Inside a timed attempt the pause is a lower bound
//!   ([`REACT`], [`GAP`]), so on a host too slow for it such a defect can go
//!   unseen in that run.
//! * Where a test shows that the command still waits for Ctrl-D, which it does
//!   with no limit, it pauses for longer than the silence
//!   ([`Prompted::assert_still_reading`]).
//! * A slow enough host can still fail a correct command: a wait that passes
//!   30 seconds, a case that was too slow in all 50 attempts, or the 10
//!   seconds that `ccsd-ctl`, and a test, wait for a reply from core.

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ccsd_protocol::{read_frame, write_frame, Frame, Message};

const PATH: &str = "/app/key";
const BROKER_PATH: &str = "/app/broker";
/// Three PEM-shaped lines that are no key, as they reach standard input.
const PIPED: &[u8] = b"-----BEGIN SYNTHETIC TEST VALUE-----\n\
U1lOVEhFVElDLW5vdC1hLWtleS03ZjNh\n\
-----END SYNTHETIC TEST VALUE-----\n";
/// Every synthetic value holds one of these on each of its lines.
const MARKERS: [&[u8]; 2] = [b"SYNTH", b"U1lOVEhFVElD"];

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

/// The bytes core must release: [`PIPED`] without its final newline.
fn stored() -> &'static [u8] {
    &PIPED[..PIPED.len() - 1]
}

fn holds_a_value(bytes: &[u8]) -> bool {
    MARKERS
        .iter()
        .any(|m| bytes.windows(m.len()).any(|w| w == *m))
}

fn private_dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

/// Collects one of the daemon's output pipes until it closes.
fn collect(mut from: impl Read + Send + 'static, into: Arc<Mutex<Vec<u8>>>) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        loop {
            match from.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => into.lock().unwrap().extend_from_slice(&chunk[..n]),
            }
        }
    })
}

struct Ccsd {
    child: Child,
    socket: PathBuf,
    output: Arc<Mutex<Vec<u8>>>,
    readers: Vec<JoinHandle<()>>,
}

impl Ccsd {
    /// The shipped `ccsd` on the store in `dir`. `store_id` opens that store;
    /// without it a new one is created.
    fn start(dir: &Path, store_id: Option<&str>, admin: bool) -> Ccsd {
        let socket = dir.join("core.sock");
        let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
        cmd.arg("--socket")
            .arg(&socket)
            .args(["--allow-uid", &me().to_string()])
            .args(["--test-software-seal", "--store"])
            .arg(dir.join("s"));
        match store_id {
            Some(id) => cmd.args(["--store-id", id]),
            None => cmd.arg("--create-store"),
        };
        if admin {
            cmd.args(["--admin", &me().to_string()]);
        }
        let mut child = cmd
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start ccsd");
        let output: Arc<Mutex<Vec<u8>>> = Arc::default();
        let readers = vec![
            collect(child.stdout.take().unwrap(), Arc::clone(&output)),
            collect(child.stderr.take().unwrap(), Arc::clone(&output)),
        ];
        let ccsd = Ccsd {
            child,
            socket,
            output,
            readers,
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while !ccsd.log().contains("listening on") {
            assert!(
                Instant::now() < deadline,
                "ccsd did not start: {}",
                ccsd.log()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        ccsd
    }

    /// The daemon's output. Call it only before a value was sent, or after the
    /// scan of [`Ccsd::stop`].
    fn log(&self) -> String {
        String::from_utf8_lossy(&self.output.lock().unwrap()).into_owned()
    }

    fn store_id(&self) -> String {
        let log = self.log();
        let line = log
            .lines()
            .find(|l| l.contains("created store"))
            .expect("a created store line");
        line.rsplit(' ').next().unwrap().to_string()
    }

    fn sock(&self) -> &str {
        self.socket.to_str().unwrap()
    }

    /// Stops the daemon and asserts that nothing it wrote holds a value.
    fn stop(mut self) {
        // SAFETY: kill on the pid of our own child.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "ccsd did not stop");
            std::thread::sleep(Duration::from_millis(20));
        }
        for r in self.readers.drain(..) {
            r.join().unwrap();
        }
        let output = self.output.lock().unwrap();
        assert!(!output.is_empty(), "no daemon output was captured");
        assert!(!holds_a_value(&output), "ccsd wrote a value (not shown)");
    }
}

impl Drop for Ccsd {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Runs `ccsd-ctl` with `input` on its standard input, and asserts that
/// neither of its outputs holds a value.
fn ctl<A: AsRef<OsStr>>(args: &[A], input: &[u8]) -> Output {
    let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
        .args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run ccsd-ctl");
    // A command refused by its arguments exits without reading, so a write may
    // find the pipe closed.
    let mut stdin = child.stdin.take().unwrap();
    if let Err(e) = stdin.write_all(input) {
        assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe);
    }
    drop(stdin);
    let o = child.wait_with_output().expect("ccsd-ctl ends");
    assert!(!holds_a_value(&o.stdout), "stdout holds a value");
    assert!(!holds_a_value(&o.stderr), "stderr holds a value");
    o
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn store_args(socket: &str, path: &str) -> Vec<String> {
    [
        "--socket",
        socket,
        "secret",
        "store",
        "--path",
        path,
        "--owner-uid",
        &me().to_string(),
    ]
    .map(String::from)
    .to_vec()
}

/// Applies a Development policy that lets this UID release [`PATH`].
fn apply_policy(ccsd: &Ccsd, dir: &Path, store_id: &str) {
    let file = dir.join("policy.json");
    std::fs::write(
        &file,
        format!(
            r#"{{"store_id":"{store_id}","policy_epoch":1,"roster_epoch":1,"rules":[
{{"id":"app-key","kind":"allow","actions":["release"],"uids":[{}],"paths":["{PATH}"],
"tiers":[0],"delivery_modes":["socket-release"]}}]}}"#,
            me()
        ),
    )
    .unwrap();
    let file = file.to_str().unwrap();
    let o = ctl(&["--socket", ccsd.sock(), "policy", "apply", file], b"");
    assert!(o.status.success(), "policy apply: {}", text(&o.stderr));
}

fn call(socket: &Path, message: Message) -> Message {
    let mut s = UnixStream::connect(socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
    write_frame(
        &mut s,
        &Frame {
            request_id: [7; 16],
            message,
        },
    )
    .unwrap();
    read_frame(&mut s).unwrap().message
}

/// `SecretRelease` of [`PATH`] answers `want` as version 1.
fn assert_released(ccsd: &Ccsd, want: &[u8]) {
    match call(&ccsd.socket, Message::SecretRelease { path: PATH.into() }) {
        Message::SecretReleased {
            path,
            version,
            secret,
        } => {
            assert_eq!((path.as_str(), version), (PATH, 1));
            assert_eq!(secret.len(), want.len(), "the released length differs");
            assert!(secret.expose() == want, "the bytes differ (not shown)");
        }
        other => panic!("no release: message type {}", other.message_type()),
    }
}

fn assert_unknown_secret(ccsd: &Ccsd) {
    match call(&ccsd.socket, Message::SecretRelease { path: PATH.into() }) {
        Message::RuntimeRefused { reason, .. } => assert_eq!(reason, "unknown secret"),
        other => panic!("not refused: message type {}", other.message_type()),
    }
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let p = entry.unwrap().path();
        if p.is_dir() {
            out.extend(files(&p));
        } else {
            out.push(p);
        }
    }
    out
}

fn assert_no_store_file_holds_a_value(dir: &Path) {
    let all = files(&dir.join("s"));
    assert!(
        all.iter().any(|f| f.ends_with("vault.db")),
        "no vault file was scanned: {all:?}"
    );
    for f in all {
        let bytes = std::fs::read(&f).unwrap();
        assert!(!holds_a_value(&bytes), "{f:?} holds a value");
    }
}

#[test]
fn a_piped_multi_line_secret_is_stored_and_released_byte_for_byte() {
    assert_eq!(stored().iter().filter(|b| **b == b'\n').count(), 2);
    let dir = private_dir();
    let ccsd = Ccsd::start(dir.path(), None, true);
    apply_policy(&ccsd, dir.path(), &ccsd.store_id());

    let o = ctl(&store_args(ccsd.sock(), PATH), PIPED);
    assert!(o.status.success(), "secret store: {}", text(&o.stderr));
    assert_eq!(
        text(&o.stdout),
        format!("stored {PATH} version 1 for UID {}\n", me())
    );
    assert_released(&ccsd, stored());

    ccsd.stop();
    assert_no_store_file_holds_a_value(dir.path());
}

#[test]
fn defeat_run_without_admin_the_piped_secret_is_refused_and_nothing_is_stored() {
    let dir = private_dir();
    // The vault and the policy, so that only the store is missing.
    let first = Ccsd::start(dir.path(), None, true);
    let store_id = first.store_id();
    apply_policy(&first, dir.path(), &store_id);
    assert_eq!(call(&first.socket, Message::VaultInit), Message::ControlOk);
    first.stop();

    let ccsd = Ccsd::start(dir.path(), Some(&store_id), false);
    let o = ctl(&store_args(ccsd.sock(), PATH), PIPED);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stderr));
    assert!(o.stdout.is_empty(), "{}", text(&o.stdout));
    let e = text(&o.stderr);
    for want in [
        "refused",
        "is not an administrator",
        &format!("--admin {}", me()),
        "nothing changed",
    ] {
        assert!(e.contains(want), "no {want:?} in {e}");
    }
    assert_unknown_secret(&ccsd);

    ccsd.stop();
    assert_no_store_file_holds_a_value(dir.path());
}

#[test]
fn refusals_name_the_fault_and_never_the_value() {
    let dir = private_dir();
    let ccsd = Ccsd::start(dir.path(), None, true);
    apply_policy(&ccsd, dir.path(), &ccsd.store_id());
    // A broker's entry, which also makes the vault.
    let uid = me().to_string();
    let o = ctl(
        &[
            "--socket",
            ccsd.sock(),
            "vault",
            "import",
            "--path",
            BROKER_PATH,
            "--owner-uid",
            &uid,
            "--tier",
            "1",
            "--provider",
            "melt-pg",
        ],
        b"SYNTHETIC-broker-value\n",
    );
    assert!(o.status.success(), "vault import: {}", text(&o.stderr));

    let long: Vec<u8> = b"SYNTH-long-"
        .iter()
        .copied()
        .cycle()
        .take(65_537)
        .collect();
    let nul: &[u8] = b"SYNTH-before-nul\0SYNTH-after-nul\n";
    let args = |extra: &[&[u8]]| {
        let mut a: Vec<std::ffi::OsString> = store_args(ccsd.sock(), PATH)
            .into_iter()
            .map(Into::into)
            .collect();
        a.extend(extra.iter().map(|e| OsStr::from_bytes(e).to_os_string()));
        a
    };
    // The extra arguments, standard input, and the fault the refusal names.
    type Case<'a> = (&'a [&'a [u8]], &'a [u8], &'a str);
    let cases: [Case; 8] = [
        (&[], b"", "no value on standard input"),
        (&[], &long, "longer than 65536 bytes"),
        (&[], nul, "NUL byte"),
        (&[b"--value", b"x"], PIPED, "--value is refused"),
        (&[b"--value", b"SYNTH-argv"], PIPED, "--value is refused"),
        (&[b"--secret=SYNTH-argv"], PIPED, "--secret is refused"),
        (&[b"SYNTH-argv"], PIPED, "unknown argument at position 5"),
        (&[b"SYNTH-argv-\xff"], PIPED, "is not UTF-8"),
    ];
    for (extra, input, fault) in cases {
        let o = ctl(&args(extra), input);
        let e = text(&o.stderr);
        assert_eq!(o.status.code(), Some(2), "{fault}: {e}");
        assert!(o.stdout.is_empty(), "{fault}: {}", text(&o.stdout));
        assert!(e.contains(fault), "no {fault:?} in {e}");
        assert!(!e.contains("panicked"), "{e}");
        // The help text says what a second store does.
        assert!(e.contains("crypto-erases the old one"), "{e}");
    }
    assert_unknown_secret(&ccsd);

    let o = ctl(&store_args(ccsd.sock(), BROKER_PATH), PIPED);
    let e = text(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "{e}");
    assert!(o.stdout.is_empty(), "{}", text(&o.stdout));
    assert!(e.contains("Vault(BadName)"), "{e}");
    assert!(e.contains("nothing changed"), "{e}");

    // The longest value goes through the wire and core.
    let longest = &long[..65_536];
    let o = ctl(&store_args(ccsd.sock(), PATH), longest);
    assert!(o.status.success(), "65536 bytes: {}", text(&o.stderr));
    assert_released(&ccsd, longest);

    ccsd.stop();
    assert_no_store_file_holds_a_value(dir.path());
}

// ---- at a pseudo-terminal ---------------------------------------------------

const CTRL_D: &str = "\x04";

/// A pseudo-terminal. `controller` is the operator's end, and `line` the end
/// the command reads, kept open to look at what the command left on it.
struct Terminal {
    controller: Option<File>,
    line: File,
    before: Settings,
}

type Settings = (
    libc::tcflag_t,
    libc::tcflag_t,
    libc::tcflag_t,
    libc::tcflag_t,
    [libc::cc_t; libc::NCCS],
);

fn termios(f: &File) -> libc::termios {
    // SAFETY: a zeroed termios is a valid out-parameter for tcgetattr.
    let mut t: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `t` is valid for writing.
    assert_eq!(unsafe { libc::tcgetattr(f.as_raw_fd(), &mut t) }, 0);
    t
}

fn set_termios(f: &File, t: &libc::termios) {
    // SAFETY: `t` is a valid termios.
    let rc = unsafe { libc::tcsetattr(f.as_raw_fd(), libc::TCSANOW, t) };
    assert_eq!(rc, 0);
}

fn settings(f: &File) -> Settings {
    let t = termios(f);
    (t.c_iflag, t.c_oflag, t.c_cflag, t.c_lflag, t.c_cc)
}

/// Reads what arrives on `f` until it is silent for 300 ms.
fn queued(mut f: &File) -> Vec<u8> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let mut p = libc::pollfd {
            fd: f.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        if unsafe { libc::poll(&mut p, 1, 300) } <= 0 {
            return out;
        }
        match f.read(&mut chunk) {
            Ok(0) | Err(_) => return out,
            Ok(n) => out.extend_from_slice(&chunk[..n]),
        }
    }
}

impl Terminal {
    fn new() -> Terminal {
        // SAFETY: plain libc calls on a descriptor this function owns. No
        // child inherits it, so dropping it closes the terminal.
        let (controller, path) = unsafe {
            let fd = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC);
            assert!(fd >= 0, "posix_openpt");
            assert_eq!(libc::grantpt(fd), 0);
            assert_eq!(libc::unlockpt(fd), 0);
            let mut name = [0 as libc::c_char; 128];
            assert_eq!(libc::ptsname_r(fd, name.as_mut_ptr(), name.len()), 0);
            let path = std::ffi::CStr::from_ptr(name.as_ptr())
                .to_string_lossy()
                .into_owned();
            (File::from_raw_fd(fd), path)
        };
        use std::os::unix::fs::OpenOptionsExt;
        let line = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(path)
            .unwrap();
        // A newline would still echo under ECHONL, so the command must clear
        // it, and then put it back.
        let mut t = termios(&line);
        t.c_lflag |= libc::ECHONL;
        set_termios(&line, &t);
        let before = settings(&line);
        Terminal {
            controller: Some(controller),
            line,
            before,
        }
    }

    fn type_in(&self, bytes: &[u8]) {
        let mut c = self.controller.as_ref().expect("an open terminal");
        c.write_all(bytes).unwrap();
    }

    /// Whether typed input is waiting to be read. The poll first hands the
    /// command's end whatever was typed, so none is still on its way.
    fn unread(&self) -> bool {
        let mut p = libc::pollfd {
            fd: self.line.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        unsafe { libc::poll(&mut p, 1, 0) > 0 }
    }

    /// Waits until the command has read all that was typed. Only at a prompt,
    /// where the terminal is out of line mode.
    fn wait_until_read(&self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.unread() {
            assert!(Instant::now() < deadline, "the input was not read");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// What the operator's screen was sent: an echo, since the command writes
    /// its own text to a pipe here.
    fn echoed(&self) -> Vec<u8> {
        queued(self.controller.as_ref().expect("an open terminal"))
    }

    /// The input still queued, a part line included. Changes the settings.
    fn leftover(&self) -> Vec<u8> {
        let mut t = termios(&self.line);
        t.c_lflag &= !libc::ICANON;
        t.c_cc[libc::VMIN] = 1;
        t.c_cc[libc::VTIME] = 0;
        set_termios(&self.line, &t);
        queued(&self.line)
    }

    /// The settings are as before, and no input is left for a shell.
    fn assert_given_back(&self, case: &str) {
        assert!(settings(&self.line) == self.before, "{case}: the settings");
        let left = self.leftover();
        assert!(left.is_empty(), "{case}: {} bytes are left", left.len());
    }
}

/// The silence the command waits for after the input ends: `QUIET_MS` in
/// `secret_prompt.rs`.
const SILENCE: Duration = Duration::from_millis(500);

/// How long a command has to react, wrongly, before a test goes on.
const REACT: Duration = Duration::from_millis(100);

fn let_it_react() {
    std::thread::sleep(REACT);
}

/// Runs `act`, whose first step starts or restarts the command's silence and
/// whose last must reach the command before [`SILENCE`] is over. False when the
/// host was too slow for that, so what followed proves nothing.
fn within_the_silence(act: impl FnOnce()) -> bool {
    let start = Instant::now();
    act();
    start.elapsed() < SILENCE - Duration::from_millis(50)
}

/// The pause between inputs that each have to start the command's silence
/// again. Short of [`SILENCE`] by enough for a busy host.
const GAP: Duration = Duration::from_millis(300);

/// Takes `steps` one after another, [`GAP`] apart, each typing more to a
/// command that waits for silence. `since` is when the typing that began that
/// wait started. False when a step reached the command too late to be sure the
/// silence after the step before was not over, so what followed proves nothing.
fn spaced_within_the_silence(terminal: &Terminal, mut since: Instant, steps: &[&dyn Fn()]) -> bool {
    for step in steps {
        std::thread::sleep(GAP);
        let start = Instant::now();
        step();
        terminal.unread();
        if since.elapsed() >= SILENCE - Duration::from_millis(50) {
            return false;
        }
        since = start;
    }
    true
}

/// Runs `attempt` until one returns true, having acted in time.
fn until_in_time(case: &str, mut attempt: impl FnMut() -> bool) {
    for n in 1..=50 {
        if attempt() {
            return;
        }
        eprintln!("{case}: attempt {n} was too slow, run again");
    }
    panic!("{case}: the host was too slow in 50 attempts");
}

/// `ccsd-ctl secret store` running with a terminal as its standard input.
struct Prompted {
    child: Child,
    stdout: Arc<Mutex<Vec<u8>>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    readers: Vec<JoinHandle<()>>,
}

impl Prompted {
    /// Starts the store of [`PATH`] and returns once it prompts. With
    /// `controlling`, the terminal is its controlling terminal, as under
    /// `ssh -t`, so closing it also signals the command.
    fn start(ccsd: &Ccsd, terminal: &Terminal, controlling: bool) -> Prompted {
        let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak());
        cmd.args(store_args(ccsd.sock(), PATH))
            .env_clear()
            .stdin(terminal.line.try_clone().unwrap())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if controlling {
            // SAFETY: setsid and ioctl are async-signal-safe, and standard
            // input is the terminal by the time this runs.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let mut child = cmd.spawn().expect("run ccsd-ctl");
        let stdout: Arc<Mutex<Vec<u8>>> = Arc::default();
        let stderr: Arc<Mutex<Vec<u8>>> = Arc::default();
        let readers = vec![
            collect(child.stdout.take().unwrap(), Arc::clone(&stdout)),
            collect(child.stderr.take().unwrap(), Arc::clone(&stderr)),
        ];
        let prompted = Prompted {
            child,
            stdout,
            stderr,
            readers,
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while !text(&prompted.stderr.lock().unwrap()).contains("end it with Ctrl-D): ") {
            assert!(Instant::now() < deadline, "no prompt");
            std::thread::sleep(Duration::from_millis(10));
        }
        prompted
    }

    fn signal(&self, signal: libc::c_int) {
        // SAFETY: kill on the pid of our own child.
        assert_eq!(unsafe { libc::kill(self.child.id() as i32, signal) }, 0);
    }

    /// Asserts that the command is still at its prompt after longer than the
    /// silence it waits for once an input ended.
    fn assert_still_reading(&mut self, case: &str) {
        std::thread::sleep(SILENCE * 2);
        assert!(
            self.child.try_wait().unwrap().is_none(),
            "{case}: it ended before Ctrl-D"
        );
    }

    /// Stops the command and returns once the kernel reports it stopped.
    fn stop_and_wait(&self) {
        self.signal(libc::SIGSTOP);
        let mut status = 0;
        // SAFETY: waits on our own child and writes `status`. A stopped child is
        // not reaped.
        let pid = unsafe { libc::waitpid(self.child.id() as i32, &mut status, libc::WUNTRACED) };
        assert_eq!(pid, self.child.id() as i32);
        assert!(libc::WIFSTOPPED(status), "not stopped: {status}");
    }

    /// Waits for the command to end, and asserts that neither of its outputs
    /// holds a value.
    fn end(mut self) -> Output {
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "ccsd-ctl did not end");
            std::thread::sleep(Duration::from_millis(10));
        };
        for r in self.readers.drain(..) {
            r.join().unwrap();
        }
        let stdout = self.stdout.lock().unwrap().clone();
        let stderr = self.stderr.lock().unwrap().clone();
        assert!(!holds_a_value(&stdout), "stdout holds a value");
        assert!(!holds_a_value(&stderr), "stderr holds a value");
        Output {
            status,
            stdout,
            stderr,
        }
    }
}

impl Drop for Prompted {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// A daemon whose [`PATH`] already holds [`stored`], the previous version.
fn ccsd_with_a_previous_version(dir: &Path) -> Ccsd {
    let ccsd = Ccsd::start(dir, None, true);
    apply_policy(&ccsd, dir, &ccsd.store_id());
    let o = ctl(&store_args(ccsd.sock(), PATH), PIPED);
    assert!(o.status.success(), "secret store: {}", text(&o.stderr));
    ccsd
}

/// The command ended refusing with `fault`, stored nothing and gave the
/// terminal back.
fn assert_nothing_taken(
    case: &str,
    ccsd: &Ccsd,
    terminal: &Terminal,
    o: Output,
    code: i32,
    fault: &str,
) {
    let e = text(&o.stderr);
    assert_eq!(o.status.code(), Some(code), "{case}: {e}");
    assert!(o.stdout.is_empty(), "{case}: {}", text(&o.stdout));
    assert!(e.contains(fault), "{case}: no {fault:?} in {e}");
    assert!(e.contains("nothing changed"), "{case}: {e}");
    assert!(!e.contains("panicked"), "{case}: {e}");
    terminal.assert_given_back(case);
    // Still version 1, with the bytes it had.
    assert_released(ccsd, stored());
}

#[test]
fn a_three_line_secret_typed_at_a_terminal_up_to_ctrl_d_is_released_byte_for_byte() {
    let dir = private_dir();
    let ccsd = Ccsd::start(dir.path(), None, true);
    apply_policy(&ccsd, dir.path(), &ccsd.store_id());
    assert_eq!(call(&ccsd.socket, Message::VaultInit), Message::ControlOk);
    let terminal = Terminal::new();
    let mut prompted = Prompted::start(&ccsd, &terminal, true);
    let quiet = termios(&terminal.line).c_lflag;
    assert_eq!(
        quiet & (libc::ECHO | libc::ECHONL | libc::ICANON | libc::ISIG),
        0
    );
    // A terminal sends a carriage return for each line break.
    let typed: Vec<u8> = PIPED
        .iter()
        .map(|b| if *b == b'\n' { b'\r' } else { *b })
        .collect();
    terminal.type_in(&typed);
    terminal.wait_until_read();
    // Nothing is sent before the end of input, however long it takes.
    std::thread::sleep(Duration::from_millis(1000));
    assert!(prompted.child.try_wait().unwrap().is_none(), "it ended");
    assert_unknown_secret(&ccsd);
    terminal.type_in(CTRL_D.as_bytes());

    let o = prompted.end();
    assert!(o.status.success(), "secret store: {}", text(&o.stderr));
    assert_eq!(
        text(&o.stdout),
        format!("stored {PATH} version 1 for UID {}\n", me())
    );
    assert!(terminal.echoed().is_empty(), "the terminal echoed");
    terminal.assert_given_back("three lines");
    assert_released(&ccsd, stored());

    ccsd.stop();
    assert_no_store_file_holds_a_value(dir.path());
}

#[test]
fn a_65536_byte_line_typed_at_a_terminal_is_stored_whole() {
    let long: Vec<u8> = b"SYNTH-long-"
        .iter()
        .copied()
        .cycle()
        .take(65_536)
        .collect();
    let case = "65536 bytes";
    // A slow attempt may find the command gone, so each has its own store.
    until_in_time(case, || {
        let dir = private_dir();
        let ccsd = Ccsd::start(dir.path(), None, true);
        apply_policy(&ccsd, dir.path(), &ccsd.store_id());
        let terminal = Terminal::new();
        let prompted = Prompted::start(&ccsd, &terminal, true);
        terminal.type_in(&long);
        terminal.wait_until_read();
        // More Ctrl-D bytes add nothing: one that comes with the first, and
        // one that comes on its own while the command waits for silence.
        let in_time = within_the_silence(|| {
            terminal.type_in(b"\x04\x04");
            terminal.wait_until_read();
            let_it_react();
            terminal.type_in(b"\x04");
            terminal.unread();
        });
        let o = prompted.end();
        if in_time {
            assert!(o.status.success(), "secret store: {}", text(&o.stderr));
            assert!(terminal.echoed().is_empty(), "the terminal echoed");
            terminal.assert_given_back(case);
            assert_released(&ccsd, &long);
        }
        ccsd.stop();
        assert_no_store_file_holds_a_value(dir.path());
        in_time
    });
}

#[test]
fn a_refused_terminal_input_stores_nothing_and_leaves_nothing_for_the_shell() {
    let dir = private_dir();
    let ccsd = ccsd_with_a_previous_version(dir.path());
    // The check for queued input sees whole lines and a part line.
    let probe = Terminal::new();
    probe.type_in(b"SYNTH-queued\rSYNTH-part");
    assert_eq!(probe.leftover().len(), "SYNTH-queued\nSYNTH-part".len());

    let over: Vec<u8> = b"SYNTH-long-"
        .iter()
        .copied()
        .cycle()
        .take(65_537)
        .collect();
    // Many lines past the limit, all read before the refusal.
    let far_over: Vec<u8> = b"SYNTH-line\r"
        .iter()
        .copied()
        .cycle()
        .take(200_000)
        .collect();
    let end = |input: &[u8]| [input, CTRL_D.as_bytes()].concat();
    let cases: [(&str, Vec<u8>, i32, &str); 8] = [
        ("empty", end(b""), 2, "no value on standard input"),
        ("NUL", end(b"SYNTH-a\r\0SYNTH-b\rSYNTH-c\r"), 2, "NUL byte"),
        ("65537 bytes", end(&over), 2, "longer than 65536 bytes"),
        ("200000 bytes", end(&far_over), 2, "longer than 65536 bytes"),
        (
            "backspace",
            end(b"SYNTH-a\x7f\rSYNTH-b\r"),
            1,
            "control character",
        ),
        (
            "arrow key",
            end(b"SYNTH-a\x1b[D\rSYNTH-b\r"),
            1,
            "control character",
        ),
        (
            "Ctrl-D inside",
            end(b"SYNTH-a\r\x04SYNTH-b\rSYNTH-part"),
            1,
            "input arrived after Ctrl-D",
        ),
        (
            "a 5000 byte line, then more",
            [&end(&over[..5000]), &b"SYNTH-b\r"[..]].concat(),
            1,
            "input arrived after Ctrl-D",
        ),
    ];
    for (case, input, code, fault) in cases {
        let terminal = Terminal::new();
        let prompted = Prompted::start(&ccsd, &terminal, true);
        terminal.type_in(&input);
        let o = prompted.end();
        assert!(terminal.echoed().is_empty(), "{case}: the terminal echoed");
        assert_nothing_taken(case, &ccsd, &terminal, o, code, fault);
    }

    // An input refused for what it holds, or for holding nothing, is read to
    // its Ctrl-D, however long that takes. The command then waits for silence,
    // so a line that arrives after the Ctrl-D is not left. The longest of
    // these is past what the reader keeps. A late line makes the answer the one
    // for input after Ctrl-D, unless the input was refused as it was read.
    let late = "input arrived after Ctrl-D";
    let more: &[u8] = b"SYNTH-rest\rSYNTH-last\r";
    let split: [(&str, &[u8], &[u8], &str); 4] = [
        ("NUL, then a pause", b"SYNTH-a\r\0SYNTH-b\r", more, late),
        ("nothing, then a pause", b"", b"", late),
        (
            "backspace, then a pause",
            b"SYNTH-a\x7f\r",
            more,
            "control character",
        ),
        ("too long, then a pause", &far_over, more, late),
    ];
    for (case, first, rest, fault) in split {
        until_in_time(case, || {
            let terminal = Terminal::new();
            let mut prompted = Prompted::start(&ccsd, &terminal, true);
            terminal.type_in(first);
            terminal.wait_until_read();
            prompted.assert_still_reading(case);
            let since = Instant::now();
            terminal.type_in(&end(rest));
            terminal.wait_until_read();
            let in_time = spaced_within_the_silence(
                &terminal,
                since,
                &[&|| terminal.type_in(b"SYNTH-late\r")],
            );
            let o = prompted.end();
            if in_time {
                assert!(terminal.echoed().is_empty(), "{case}: the terminal echoed");
                assert_nothing_taken(case, &ccsd, &terminal, o, 1, fault);
            }
            in_time
        });
    }

    // Input typed before the prompt: the terminal itself echoes it then. The
    // command reads on to Ctrl-D, and then waits for silence.
    until_in_time("early", || {
        let terminal = Terminal::new();
        terminal.type_in(b"SYNTH-early\r");
        assert!(terminal.unread(), "the early line is not there");
        assert!(!terminal.echoed().is_empty());
        let mut prompted = Prompted::start(&ccsd, &terminal, true);
        prompted.assert_still_reading("early");
        let since = Instant::now();
        terminal.type_in(&end(b"SYNTH-b\rSYNTH-c\r"));
        terminal.wait_until_read();
        let in_time =
            spaced_within_the_silence(&terminal, since, &[&|| terminal.type_in(b"SYNTH-late\r")]);
        let o = prompted.end();
        if in_time {
            assert!(terminal.echoed().is_empty(), "early: the terminal echoed");
            assert_nothing_taken("early", &ccsd, &terminal, o, 1, "before the prompt");
        }
        in_time
    });

    ccsd.stop();
    assert_no_store_file_holds_a_value(dir.path());

    // A part line that arrives on its own, after the command read Ctrl-D and
    // while it waits for silence. A slow attempt may store, so each has its
    // own store.
    let case = "Ctrl-D, then a part line";
    until_in_time(case, || {
        let dir = private_dir();
        let ccsd = ccsd_with_a_previous_version(dir.path());
        let terminal = Terminal::new();
        let prompted = Prompted::start(&ccsd, &terminal, true);
        let in_time = within_the_silence(|| {
            terminal.type_in(&end(b"SYNTH-a\rSYNTH-b\r"));
            terminal.wait_until_read();
            let_it_react();
            terminal.type_in(b"SYNTH-late");
            terminal.unread();
        });
        let o = prompted.end();
        if in_time {
            let fault = "input arrived after Ctrl-D";
            assert_nothing_taken(case, &ccsd, &terminal, o, 1, fault);
        }
        ccsd.stop();
        assert_no_store_file_holds_a_value(dir.path());
        in_time
    });
}

#[test]
fn an_interrupted_terminal_input_stores_nothing_and_leaves_nothing_for_the_shell() {
    let dir = private_dir();
    let ccsd = ccsd_with_a_previous_version(dir.path());
    // Each late input starts the silence again, with a signal or a Ctrl-D
    // among them: three arrive, each after a gap.
    let case = "Ctrl-C, then late input";
    until_in_time(case, || {
        let terminal = Terminal::new();
        let prompted = Prompted::start(&ccsd, &terminal, true);
        let since = Instant::now();
        terminal.type_in(b"SYNTH-a\r\x03");
        terminal.wait_until_read();
        let in_time = spaced_within_the_silence(
            &terminal,
            since,
            &[
                &|| terminal.type_in(b"SYNTH-late-1\r"),
                &|| {
                    prompted.signal(libc::SIGTERM);
                    terminal.type_in(b"SYNTH-late-2\r\x04");
                },
                &|| terminal.type_in(b"SYNTH-late-3"),
            ],
        );
        let o = prompted.end();
        if in_time {
            assert!(terminal.echoed().is_empty(), "{case}: the terminal echoed");
            assert_nothing_taken(case, &ccsd, &terminal, o, 1, "interrupted at the prompt");
        }
        in_time
    });
    // Keys, with the rest of a paste behind them.
    for (case, key) in [
        ("Ctrl-C", 0x03u8),
        ("Ctrl-backslash", 0x1c),
        ("Ctrl-Z", 0x1a),
    ] {
        until_in_time(case, || {
            let terminal = Terminal::new();
            let prompted = Prompted::start(&ccsd, &terminal, true);
            // More arrives on its own after the command read the key.
            let in_time = within_the_silence(|| {
                terminal.type_in(&[&b"SYNTH-a\r"[..], &[key], b"SYNTH-b\rSYNTH-part"].concat());
                terminal.wait_until_read();
                let_it_react();
                terminal.type_in(b"\rSYNTH-late\r");
                terminal.unread();
            });
            let o = prompted.end();
            if in_time {
                assert!(terminal.echoed().is_empty(), "{case}: the terminal echoed");
                assert_nothing_taken(case, &ccsd, &terminal, o, 1, "interrupted at the prompt");
            }
            in_time
        });
    }
    // Signals, part way through a value.
    for signal in [
        libc::SIGINT,
        libc::SIGQUIT,
        libc::SIGTERM,
        libc::SIGHUP,
        libc::SIGTSTP,
        libc::SIGUSR1,
        // Stopped, then continued.
        libc::SIGSTOP,
    ] {
        let case = format!("signal {signal}");
        until_in_time(&case, || {
            let terminal = Terminal::new();
            let prompted = Prompted::start(&ccsd, &terminal, true);
            terminal.type_in(b"SYNTH-a\rSYNTH-part");
            terminal.wait_until_read();
            let reported = if signal == libc::SIGSTOP {
                prompted.stop_and_wait();
                libc::SIGCONT
            } else {
                signal
            };
            // More arrives after the signal.
            let in_time = within_the_silence(|| {
                prompted.signal(reported);
                let_it_react();
                terminal.type_in(b"\rSYNTH-late\r");
                terminal.unread();
            });
            let o = prompted.end();
            if in_time {
                assert!(terminal.echoed().is_empty(), "{case}: the terminal echoed");
                let fault = format!("interrupted by signal {reported}");
                assert_nothing_taken(&case, &ccsd, &terminal, o, 1, &fault);
            }
            in_time
        });
    }

    ccsd.stop();
    assert_no_store_file_holds_a_value(dir.path());
}

/// The command that lost its terminal failed and printed no success. A second
/// signal of the loss may end it before it speaks.
fn assert_lost(case: &str, o: &Output, controlling: bool) {
    let e = text(&o.stderr);
    assert!(!o.status.success(), "{case}: it succeeded");
    assert!(o.stdout.is_empty(), "{case}: {}", text(&o.stdout));
    assert!(!e.contains("panicked"), "{case}: {e}");
    match o.status.signal() {
        Some(s) => assert!(
            controlling && s == libc::SIGHUP,
            "{case}: ended by signal {s}"
        ),
        None => assert!(
            e.contains("nothing changed")
                && (e.contains("the terminal closed") || e.contains("interrupted by signal")),
            "{case}: {e}"
        ),
    }
}

#[test]
fn a_dropped_terminal_stores_nothing() {
    let dir = private_dir();
    let ccsd = ccsd_with_a_previous_version(dir.path());
    for controlling in [true, false] {
        // Part of a line, and whole lines, with no Ctrl-D. The command holds
        // them when the terminal goes.
        for typed in [&b"SYNTH-part"[..], b"SYNTH-a\rSYNTH-b\r"] {
            let case = format!("controlling {controlling}, {} bytes", typed.len());
            let mut terminal = Terminal::new();
            let mut prompted = Prompted::start(&ccsd, &terminal, controlling);
            terminal.type_in(typed);
            terminal.wait_until_read();
            // With no Ctrl-D the command takes nothing, however long the
            // silence. A pause shorter than the silence would not show it: the
            // loss would still refuse a value a wrong command had ended.
            prompted.assert_still_reading(&case);
            drop(terminal.controller.take());
            assert_lost(&case, &prompted.end(), controlling);
            assert_released(&ccsd, stored());
        }
    }
    ccsd.stop();
    assert_no_store_file_holds_a_value(dir.path());

    // A value whose Ctrl-D the loss follows, within the silence. A slow
    // attempt may store, so each has its own store.
    for controlling in [true, false] {
        let case = format!("controlling {controlling}, lost after Ctrl-D");
        until_in_time(&case, || {
            let dir = private_dir();
            let ccsd = ccsd_with_a_previous_version(dir.path());
            let mut terminal = Terminal::new();
            let prompted = Prompted::start(&ccsd, &terminal, controlling);
            let in_time = within_the_silence(|| {
                terminal.type_in(b"SYNTH-a\r\x04");
                terminal.wait_until_read();
                let_it_react();
                drop(terminal.controller.take());
            });
            let o = prompted.end();
            if in_time {
                assert_lost(&case, &o, controlling);
                assert_released(&ccsd, stored());
            }
            ccsd.stop();
            assert_no_store_file_holds_a_value(dir.path());
            in_time
        });
    }
}
