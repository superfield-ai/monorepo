//! `ccsd-ctl` waits `CTL_CORE_TIMEOUT` for core's reply and then refuses by
//! name (`ccsd/docs/testing-design.md`, "Time bounds under disk stall"). The
//! real binary runs against a socket that accepts and never replies, once for
//! each of the clients it reaches core with.

use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ccsd_core::provider_client::CTL_CORE_TIMEOUT;

/// The bound the testing design states, written out so a change shows here.
const BOUND: Duration = Duration::from_secs(60);

#[test]
fn ccsd_ctl_refuses_by_name_when_core_never_replies() {
    assert_eq!(CTL_CORE_TIMEOUT, BOUND);
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s");
    let listener = UnixListener::bind(&socket).unwrap();
    // Every connection is held open and never answered.
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for connection in listener.incoming() {
            held.push(connection);
        }
    });
    let out = dir.path().join("key.pem");
    let out = out.to_str().unwrap();
    // The command, and the refusal it must name. One per client path.
    let cases: [(&[&str], &str); 4] = [
        (&["reconcile", "confirm"], "sent no reply"),
        (
            &["signing-key", "public", "--name", "k", "--out", out],
            "sent no reply",
        ),
        (&["fence", "status"], "fence status: Transport"),
        (&["seal", "erase-retired"], "seal erase-retired: Transport"),
    ];
    std::thread::scope(|scope| {
        for (args, refusal) in cases {
            let socket = &socket;
            scope.spawn(move || {
                let begun = Instant::now();
                let mut child =
                    Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
                        .arg("--socket")
                        .arg(socket)
                        .args(args)
                        .env_clear()
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .spawn()
                        .unwrap();
                while child.try_wait().unwrap().is_none() {
                    if begun.elapsed() > BOUND * 2 {
                        child.kill().unwrap();
                        child.wait().unwrap();
                        panic!("{args:?} still waits after {:?}", begun.elapsed());
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                let waited = begun.elapsed();
                let done = child.wait_with_output().unwrap();
                let err = String::from_utf8_lossy(&done.stderr);
                assert!(!done.status.success(), "{args:?} reported success");
                assert!(err.contains(refusal), "{args:?} said {err:?}");
                assert!(done.stdout.is_empty(), "{args:?} printed a result");
                assert!(waited >= BOUND, "{args:?} gave up after only {waited:?}");
            });
        }
    });
}
