//! `ccsd-ctl secret store` against the shipped `ccsd` (feature
//! `ccsd-ctl-secret-store-from-stdin`, ADR 0012 "Store").
//!
//! Both commands are child processes with an empty environment, and the value
//! reaches `ccsd-ctl` only through its standard input. Every value here is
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
//! Honest scope: the daemon, the operator and the owner are one host UID. The
//! terminal prompt is the one `vault import` uses (`operator_cli.rs`), and no
//! test here drives it.

use std::ffi::OsStr;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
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
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ccsd"));
        cmd.arg("--socket")
            .arg(&socket)
            .args(["--allow-uid", &me().to_string()])
            .arg("--store")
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
    let mut child = Command::new(env!("CARGO_BIN_EXE_ccsd-ctl"))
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
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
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
