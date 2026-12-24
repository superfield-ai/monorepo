//! `melt cred ROLE ARGS` is CCSD's program of ROLE, unchanged (feature `melt-cred-command-passes-through-to-ccsd`).
//!
//! REAL: the `melt` program, CCSD's own thirteen programs built with cargo, and a real core on the operator seal, both
//! started as `melt cred`, on a new store in a temporary directory. Nothing is a double. One host and one UID.
//!
//! Defeat runs, by hand: point `ctl` at the entry point of `core` in the role table of `src/cred.rs`, and
//! `every_role_answers_as_its_ccsd_program` fails naming `ctl`. Read one byte of standard input before the call, and
//! `nothing_is_read_before_the_call` fails: the value one byte too long is then stored.

mod support_ccsd;
// Shared with the deploy tests: not every item is used here.
#[allow(dead_code)]
mod support_ccsd_proc;

use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use support_ccsd::{me, Dir};
use support_ccsd_proc::{ccsd_args, ccsd_bin, ctl_cmd, text, Proc, SealService};

/// Each role and the CCSD program it must be.
const ROLES: [(&str, &str); 13] = [
    ("core", "ccsd"),
    ("ctl", "ccsd-ctl"),
    ("approver", "ccsd-approver"),
    ("seal-service", "ccsd-seal-service"),
    ("pg-broker", "ccsd-pg-broker"),
    ("provider-broker", "ccsd-provider-broker"),
    ("proxy", "ccsd-proxy"),
    ("monitor", "ccsd-monitor"),
    ("mcp", "ccsd-mcp"),
    ("audit-shipper", "ccsd-audit-shipper"),
    ("audit-sink", "ccsd-audit-sink"),
    ("audit-verifier", "ccsd-audit-verifier"),
    ("checkpoint-store", "ccsd-checkpoint-store"),
];

fn melt() -> Command {
    Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
}

fn melt_cred(role: &str) -> Command {
    let mut cmd = melt();
    cmd.args(["cred", role]);
    cmd
}

/// Runs `cmd` with an empty environment and `stdin` piped in.
fn output(mut cmd: Command, stdin: &[u8]) -> Output {
    let mut child = cmd
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the program");
    // A program refused by its arguments ends without reading, so the pipe may be closed.
    if let Err(e) = child.stdin.take().unwrap().write_all(stdin) {
        assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe);
    }
    child.wait_with_output().unwrap()
}

/// Standard error without the thread number Rust prints in a panic message, which is the process's own.
fn stderr_without_thread_number(o: &Output) -> String {
    let err = String::from_utf8_lossy(&o.stderr).into_owned();
    let Some((before, rest)) = err.split_once("thread 'main' (") else {
        return err;
    };
    let (number, after) = rest.split_once(')').expect("a closed thread number");
    assert!(number.bytes().all(|b| b.is_ascii_digit()), "{err}");
    format!("{before}thread 'main'{after}")
}

fn assert_same(what: &str, melt: &Output, ccsd: &Output) {
    assert_eq!(melt.status.code(), ccsd.status.code(), "{what}: status");
    assert_eq!(
        String::from_utf8_lossy(&melt.stdout),
        String::from_utf8_lossy(&ccsd.stdout),
        "{what}: standard output"
    );
    assert_eq!(
        stderr_without_thread_number(melt),
        stderr_without_thread_number(ccsd),
        "{what}: standard error"
    );
}

#[test]
fn every_role_answers_as_its_ccsd_program() {
    let refused = ["--melt-cred-no-such-argument"];
    let mut answers = std::collections::BTreeSet::new();
    for (role, program) in ROLES {
        let mut through = melt_cred(role);
        through.args(refused);
        let mut own = Command::new(ccsd_bin(program));
        own.args(refused);
        let (through, own) = (output(through, b""), output(own, b""));
        assert!(!own.status.success(), "{program} took {refused:?}");
        assert_same(
            &format!("melt cred {role} against {program}"),
            &through,
            &own,
        );
        answers.insert(own.stderr);
    }
    // Each program has an answer of its own, so a role that ran another program would not match.
    assert_eq!(answers.len(), ROLES.len(), "two programs answer alike");
}

#[test]
fn a_command_that_succeeds_is_the_same() {
    let dir = Dir::new("cred-policy");
    let file = dir.0.join("policy.json");
    std::fs::write(
        &file,
        format!(
            r#"{{"store_id":"{}","policy_epoch":1,"roster_epoch":1,"rules":[{{"id":"r","kind":"allow","actions":["release"],"uids":[{}],"paths":["/app/key"],"tiers":[1],"max_local_lifetime_secs":60,"delivery_modes":["socket-release"]}}]}}"#,
            "ab".repeat(16),
            me()
        ),
    )
    .unwrap();
    let args = ["policy", "check", file.to_str().unwrap()];
    let mut through = melt_cred("ctl");
    through.args(args);
    let (through, own) = (output(through, b""), ctl_cmd(&args, b""));
    assert_eq!(own.status.code(), Some(0), "{:?}", text(&own));
    assert!(!own.stdout.is_empty());
    assert_same("policy check", &through, &own);
}

/// `melt cred core` on a new store, sealed by `melt cred seal-service`.
struct Core {
    core: Proc,
    _seal: SealService,
    socket: PathBuf,
    _dir: Dir,
}

impl Core {
    fn start(name: &str) -> Core {
        let dir = Dir::new(name);
        let sub = |n: &str| {
            let d = dir.0.join(n);
            private_dir(&d);
            d
        };
        let (seal_dir, store) = (sub("seal"), sub("store"));
        let seal = SealService::start_as(melt_cred("seal-service"), &seal_dir);
        let socket = dir.0.join("core.sock");
        let admin = ["--create-store", "--admin", &me().to_string()].map(String::from);
        let mut cmd = melt_cred("core");
        cmd.arg("--socket")
            .arg(&socket)
            .args(ccsd_args(&store, &seal, &admin));
        Core {
            core: Proc::spawn(cmd, "listening on"),
            _seal: seal,
            socket,
            _dir: dir,
        }
    }

    /// `--socket S` and `args`.
    fn args(&self, args: &[&str]) -> Vec<String> {
        [&["--socket", self.socket.to_str().unwrap()], args]
            .concat()
            .into_iter()
            .map(String::from)
            .collect()
    }

    /// `melt cred ctl --socket S ARGS` with `stdin` piped in.
    fn ctl(&self, args: &[&str], stdin: &[u8]) -> Output {
        let mut cmd = melt_cred("ctl");
        cmd.args(self.args(args));
        output(cmd, stdin)
    }
}

fn private_dir(d: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir(d).unwrap();
    std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn a_real_core_runs_under_melt_cred() {
    let mut core = Core::start("cred-core");
    let uid = me().to_string();
    let import = [
        "vault",
        "import",
        "--path",
        "/melt/db/postgres",
        "--owner-uid",
        &uid,
        "--tier",
        "1",
        "--provider",
        "melt-pg",
    ];
    let first = core.ctl(&import, b"SYNTH-first\n");
    let (out, err) = text(&first);
    assert_eq!(first.status.code(), Some(0), "{out}{err}");
    assert!(
        out.starts_with("imported /melt/db/postgres version 1 "),
        "{out}"
    );

    // The path now holds a version, so the same import is refused, in `ccsd-ctl`'s words.
    let again = core.ctl(&import, b"SYNTH-second\n");
    let args = core.args(&import);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let own = ctl_cmd(&args, b"SYNTH-second\n");
    let (out, err) = text(&own);
    assert_eq!(own.status.code(), Some(1), "{out}{err}");
    assert!(err.contains("--replace"), "{err}");
    assert_same("a second import", &again, &own);

    core.core.stop();
    assert_eq!(core.core.child.wait().unwrap().code(), Some(0));
    // The line reaches this process through a pipe a thread reads.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !core
        .core
        .log()
        .lines()
        .any(|l| l == "ccsd: store closed cleanly")
    {
        assert!(Instant::now() < deadline, "{}", core.core.log());
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn an_argument_that_is_not_utf8_gets_ccsds_answer() {
    let args = [OsStr::new("policy"), OsStr::from_bytes(b"shown\xff")];
    let mut through = melt_cred("ctl");
    through.args(args);
    let mut own = Command::new(ccsd_bin("ccsd-ctl"));
    own.args(args);
    let (through, own) = (output(through, b""), output(own, b""));
    let (_, err) = text(&through);
    assert_eq!(through.status.code(), Some(2), "{err}");
    assert!(
        err.starts_with("ccsd-ctl: argument 2 is not UTF-8 (not shown)\n"),
        "{err}"
    );
    assert!(!err.contains("panicked"), "{err}");
    assert_same("an argument that is not UTF-8", &through, &own);
}

/// The role lines of Melt's own answer, each as its role and its program.
fn role_lines(text: &str) -> Vec<(&str, &str)> {
    text.lines()
        .filter(|l| l.starts_with("  "))
        .map(|l| {
            let mut words = l.split_whitespace();
            let row = (words.next().unwrap(), words.next().unwrap());
            assert_eq!(words.next(), None, "{l}");
            row
        })
        .collect()
}

#[test]
fn melt_answers_only_for_the_role_word() {
    let run = |args: &[&str]| {
        let mut cmd = melt();
        cmd.args(args);
        output(cmd, b"")
    };

    let help = run(&["cred", "--help"]);
    let (out, err) = text(&help);
    assert_eq!(help.status.code(), Some(0), "{err}");
    assert_eq!(role_lines(&out), ROLES);
    assert!(err.is_empty(), "{err}");

    let none = run(&["cred"]);
    let (out, err) = text(&none);
    assert_eq!(none.status.code(), Some(2), "{err}");
    assert!(out.is_empty(), "{out}");
    assert_eq!(role_lines(&err), ROLES);

    // The second is CCSD's test fixture, which is never shipped.
    for word in ["no-such-role", "idgw-fixture"] {
        let o = run(&["cred", word]);
        let (out, err) = text(&o);
        assert_eq!(o.status.code(), Some(2), "{err}");
        assert!(out.is_empty(), "{out}");
        assert!(err.lines().next().unwrap().contains(word), "{err}");
        assert_eq!(role_lines(&err), ROLES);
    }

    // After a role, `--help` is CCSD's to answer.
    let ctl = run(&["cred", "ctl", "--help"]);
    assert!(text(&ctl).1.starts_with("ccsd-ctl: "), "{:?}", text(&ctl));
    assert_same("ctl --help", &ctl, &ctl_cmd(&["--help"], b""));

    let usage = run(&[]);
    assert_eq!(usage.status.code(), Some(2));
    assert!(text(&usage)
        .1
        .contains("| melt cred [--settings FILE | --no-settings] [--show] ROLE [ARGS...] |"));
}

#[test]
fn nothing_is_read_before_the_call() {
    let core = Core::start("cred-stdin");
    let uid = me().to_string();
    let store = ["secret", "store", "--path", "/app/key", "--owner-uid", &uid];
    let value = vec![b'v'; 65537];

    // `ccsd-ctl` takes 65536 bytes and not one more, so a byte taken before the call would show at this edge.
    let longest = core.ctl(&store, &value[..65536]);
    let (out, err) = text(&longest);
    assert_eq!(longest.status.code(), Some(0), "{out}{err}");
    assert_eq!(out, format!("stored /app/key version 1 for UID {uid}\n"));

    let over = core.ctl(&store, &value);
    let (out, err) = text(&over);
    assert_eq!(over.status.code(), Some(2), "{out}{err}");
    assert!(out.is_empty(), "{out}");
    assert!(err.contains("longer than 65536 bytes"), "{err}");
}
