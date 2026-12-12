//! The shipped `ccsd` and `ccsd-ctl` binaries as processes, for the deploy tests that need a real core with its own
//! command line (`tests/deploy_pg_rotation.rs`, `tests/deploy_redeploy_after_stop.rs`).

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::support_ccsd::me;

// ---- bytes -------------------------------------------------------------------

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex16(s: &str) -> [u8; 16] {
    assert_eq!(s.len(), 32, "{s:?}");
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap();
    }
    out
}

// ---- the binaries ------------------------------------------------------------

/// A binary of `ccsd-core`, built once per test process with cargo.
pub fn ccsd_bin(name: &'static str) -> PathBuf {
    static BINS: OnceLock<Mutex<BTreeMap<&'static str, PathBuf>>> = OnceLock::new();
    let mut map = BINS.get_or_init(Default::default).lock().unwrap();
    map.entry(name)
        .or_insert_with(|| {
            let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
            let out = Command::new(cargo)
                .args(["build", "-q", "-p", "ccsd-core", "--bin", name])
                .arg("--message-format=json")
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .stderr(Stdio::inherit())
                .output()
                .expect("run cargo build for a ccsd binary");
            assert!(
                out.status.success(),
                "cargo build -p ccsd-core --bin {name} failed"
            );
            let stdout = String::from_utf8(out.stdout).unwrap();
            let suffix = format!("/{name}");
            PathBuf::from(
                stdout
                    .lines()
                    .filter_map(|l| l.split("\"executable\":\"").nth(1))
                    .filter_map(|r| r.split('"').next())
                    .find(|p| p.ends_with(&suffix))
                    .unwrap_or_else(|| panic!("cargo reported no {name} executable")),
            )
        })
        .clone()
}

// ---- processes ---------------------------------------------------------------

/// A child with piped stderr, kept as text. Killed and reaped on drop.
pub struct Proc {
    pub child: Child,
    stderr: Arc<Mutex<String>>,
}

impl Proc {
    pub fn spawn(mut cmd: Command, ready: &str) -> Proc {
        cmd.env_clear();
        Proc::spawn_with_env(cmd, ready)
    }

    /// [`Proc::spawn`] with the environment `cmd` already has.
    pub fn spawn_with_env(mut cmd: Command, ready: &str) -> Proc {
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn");
        let stderr = Arc::new(Mutex::new(String::new()));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        let sink = Arc::clone(&stderr);
        let ready = ready.to_string();
        std::thread::spawn(move || {
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                sink.lock().unwrap().push_str(&line);
                if line.contains(&ready) {
                    let _ = tx.send(());
                }
                line.clear();
            }
        });
        if rx.recv_timeout(Duration::from_secs(60)).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("did not start: {}", stderr.lock().unwrap());
        }
        Proc { child, stderr }
    }

    pub fn log(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    pub fn stop(&mut self) {
        // SAFETY: kill on the pid of our own child.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "a child did not stop");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

pub fn ctl_cmd(args: &[&str], stdin: &[u8]) -> Output {
    let mut child = Command::new(ccsd_bin("ccsd-ctl"))
        .args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run ccsd-ctl");
    let mut input = child.stdin.take().unwrap();
    let _ = input.write_all(stdin);
    drop(input);
    child.wait_with_output().unwrap()
}

pub fn text(o: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

// ---- core --------------------------------------------------------------------

pub fn start_ccsd(sock: &Path, args: &[String]) -> Proc {
    let mut cmd = Command::new(ccsd_bin("ccsd"));
    cmd.arg("--socket").arg(sock).args(args);
    Proc::spawn(cmd, "listening on")
}

pub fn ccsd_args(store: &Path, extra: &[String]) -> Vec<String> {
    let mut a = vec![
        "--allow-uid".to_string(),
        me().to_string(),
        "--store".to_string(),
        store.join("s").display().to_string(),
    ];
    // A store with no seal service is the software-sealed development host
    // (feature `ccsd-software-seal-refuses-non-dev-host`, ccsd ADR 0005).
    if !extra.iter().any(|x| x == "--seal-service") {
        a.push("--dev-software-seal".to_string());
    }
    a.extend(extra.iter().cloned());
    a
}
