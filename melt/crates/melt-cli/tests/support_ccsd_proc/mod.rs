//! The shipped `ccsd` and `ccsd-ctl` binaries as processes, for the deploy tests that need a real core with its own
//! command line (`tests/deploy_pg_rotation.rs`, `tests/deploy_redeploy_after_stop.rs`), and on the operator seal
//! (`tests/init_host_remote_seal.rs`).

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

/// A binary of `ccsd-core` or `ccsd-audit`, built once per test process with cargo.
pub fn ccsd_bin(name: &'static str) -> PathBuf {
    static BINS: OnceLock<Mutex<BTreeMap<&'static str, PathBuf>>> = OnceLock::new();
    let mut map = BINS.get_or_init(Default::default).lock().unwrap();
    map.entry(name)
        .or_insert_with(|| {
            let package = if name.starts_with("ccsd-audit-") || name == "ccsd-checkpoint-store" {
                "ccsd-audit"
            } else {
                "ccsd-core"
            };
            let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
            let out = Command::new(cargo)
                .args(["build", "-q", "-p", package, "--bin", name])
                .arg("--message-format=json")
                .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
                .stderr(Stdio::inherit())
                .output()
                .expect("run cargo build for a ccsd binary");
            assert!(
                out.status.success(),
                "cargo build -p {package} --bin {name} failed"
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

/// Core's flags for the store under `store`, sealed by `seal`: no software seal is left (feature
/// `ccsd-software-seal-retired`, ccsd ADR 0022), so every store start names `--seal-service`.
pub fn ccsd_args(store: &Path, seal: &SealService, extra: &[String]) -> Vec<String> {
    let mut a = vec![
        "--allow-uid".to_string(),
        me().to_string(),
        "--store".to_string(),
        store.join("s").display().to_string(),
    ];
    a.extend(seal.ccsd_flags());
    a.extend(extra.iter().cloned());
    a
}

// ---- the operator seal -------------------------------------------------------

/// The shipped `ccsd-seal-service`, holding CCSD's KEK in a directory of its own (ccsd ADR 0022), for a core started
/// with [`SealService::ccsd_flags`]. The host guide `melt new` writes starts CCSD this way (feature
/// `melt-host-guide-uses-remote-operator-seal`). On one host the socket is the service's own, with no ssh forward.
#[allow(dead_code)]
pub struct SealService {
    pub proc: Proc,
    /// The service's KEK directory.
    pub dir: PathBuf,
    pub socket: PathBuf,
    /// The service's public key, hex, which core pins.
    pub key: String,
}

#[allow(dead_code)]
impl SealService {
    /// Starts the service with its KEK in `dir/key` and its socket at `dir/seal.sock`.
    pub fn start(dir: &Path) -> SealService {
        SealService::start_as(Command::new(ccsd_bin("ccsd-seal-service")), dir)
    }

    /// [`SealService::start`] with `cmd` as the service's program, such as `melt cred seal-service`.
    pub fn start_as(mut cmd: Command, dir: &Path) -> SealService {
        let (key_dir, socket) = (dir.join("key"), dir.join("seal.sock"));
        cmd.arg("--dir")
            .arg(&key_dir)
            .arg("--socket")
            .arg(&socket)
            .args(["--allow-uid", &me().to_string()]);
        let proc = Proc::spawn(cmd, "listening on");
        let log = proc.log();
        let key = log
            .lines()
            .find_map(|l| l.strip_prefix("ccsd-seal-service: public key "))
            .unwrap_or_else(|| panic!("no public key line: {log}"))
            .trim()
            .to_string();
        SealService {
            proc,
            dir: key_dir,
            socket,
            key,
        }
    }

    /// The flags that make core keep no KEK of its own and ask this service, pinned to its UID and key.
    pub fn ccsd_flags(&self) -> Vec<String> {
        vec![
            "--seal-service".to_string(),
            self.socket.display().to_string(),
            "--seal-service-uid".to_string(),
            me().to_string(),
            "--seal-service-key".to_string(),
            self.key.clone(),
        ]
    }

    /// The service's KEK bytes, after the 16-byte header of `software.kek`.
    pub fn kek(&self) -> Vec<u8> {
        let k = std::fs::read(self.dir.join("software.kek")).expect("the service's KEK");
        assert_eq!(k.len(), 48);
        k[16..].to_vec()
    }
}

/// [`start_ccsd`] on the operator seal: the seal service starts first, in `seal_dir`, and core opens `store` with
/// [`ccsd_args`] and `extra`, with the service's flags.
#[allow(dead_code)]
pub fn start_ccsd_sealed(
    sock: &Path,
    store: &Path,
    extra: &[String],
    seal_dir: &Path,
) -> (Proc, SealService) {
    let seal = SealService::start(seal_dir);
    (start_ccsd(sock, &ccsd_args(store, &seal, extra)), seal)
}

/// Every path under `dir` that is a software KEK: a `kek` directory, a file whose name starts with `software.kek`, or
/// a file that holds one of `keys`.
#[allow(dead_code)]
pub fn kek_paths_under(dir: &Path, keys: &[&[u8]]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Ok(kind) = e.file_type() else { continue };
            if kind.is_dir() {
                if name == "kek" {
                    found.push(e.path());
                }
                dirs.push(e.path());
            } else if kind.is_file() {
                let bytes = std::fs::read(e.path()).unwrap_or_default();
                if name.starts_with("software.kek")
                    || keys.iter().any(|k| bytes.windows(k.len()).any(|w| w == *k))
                {
                    found.push(e.path());
                }
            }
        }
    }
    found
}
