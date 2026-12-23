//! A real `ccsd` daemon for a test. It is built with cargo and run as a process, so Platform links no
//! CCSD crate. Each daemon gets its own directory and socket, and allows only this user's UID.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use melt_cred::ccsd::CcsdClient;

/// The `ccsd` binary, built once per test process.
pub fn ccsd_bin() -> &'static PathBuf {
    &bins().0
}

/// `ccsd` and `ccsd-seal-service`, built once per test process.
fn bins() -> &'static (PathBuf, PathBuf) {
    static BIN: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();
    BIN.get_or_init(|| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let out = Command::new(cargo)
            .args([
                "build",
                "-q",
                "-p",
                "ccsd-core",
                "--bin",
                "ccsd",
                "--bin",
                "ccsd-seal-service",
                "--message-format=json",
            ])
            .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .stderr(Stdio::inherit())
            .output()
            .expect("run cargo build for ccsd");
        assert!(out.status.success(), "cargo build -p ccsd-core failed");
        let stdout = String::from_utf8(out.stdout).unwrap();
        let find = |name: &str| {
            let end = format!("/{name}");
            PathBuf::from(
                stdout
                    .lines()
                    .filter_map(|l| l.split("\"executable\":\"").nth(1))
                    .filter_map(|r| r.split('"').next())
                    .find(|p| p.ends_with(&end))
                    .unwrap_or_else(|| panic!("cargo reported no {name} executable")),
            )
        };
        (find("ccsd"), find("ccsd-seal-service"))
    })
}

/// Starts `ccsd-seal-service` with its KEK in `dir/seal` and its socket at `dir/seal.sock`, and returns it with the
/// flags that make `ccsd` keep no KEK and ask it, pinned to `uid`: no software seal is left (feature
/// `ccsd-software-seal-retired`, ccsd ADR 0022).
fn seal_service(dir: &Path, uid: u32) -> (Child, Vec<String>) {
    use std::io::BufRead;
    let socket = dir.join("seal.sock");
    let mut child = Command::new(&bins().1)
        .arg("--dir")
        .arg(dir.join("seal"))
        .arg("--socket")
        .arg(&socket)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut err = std::io::BufReader::new(child.stderr.take().unwrap());
    let (mut key, mut line) = (None, String::new());
    while err.read_line(&mut line).unwrap_or(0) > 0 {
        if let Some(k) = line.strip_prefix("ccsd-seal-service: public key ") {
            key = Some(k.trim().to_owned());
        }
        if line.contains("listening on") {
            break;
        }
        line.clear();
    }
    let key = key.unwrap_or_else(|| panic!("ccsd-seal-service printed no public key: {line}"));
    // Keep its stderr open, so a later line never meets a closed pipe.
    std::thread::spawn(move || std::io::copy(&mut err, &mut std::io::sink()));
    let flags = vec![
        "--seal-service".into(),
        socket.display().to_string(),
        "--seal-service-uid".into(),
        uid.to_string(),
        "--seal-service-key".into(),
        key,
    ];
    (child, flags)
}

pub struct Ccsd {
    child: Child,
    pub socket: PathBuf,
    dir: PathBuf,
    store: bool,
    /// The seal service of a daemon with a store.
    seal: Option<Child>,
}

impl Ccsd {
    pub fn start() -> Ccsd {
        let dir = std::env::temp_dir().join(format!(
            "platform-ccsd-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("ccsd.sock");
        let (child, seal) = Ccsd::spawn(&socket, false);
        Ccsd {
            child,
            socket,
            dir,
            store: false,
            seal,
        }
    }

    /// A daemon with a fresh store and this UID as its administrator, so `melt init-host` can store database role
    /// passwords in it (ccsd architecture, "The daemon's runtime configuration").
    pub fn start_with_store() -> Ccsd {
        let dir = std::env::temp_dir().join(format!(
            "platform-ccsd-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("ccsd.sock");
        let (child, seal) = Ccsd::spawn(&socket, true);
        Ccsd {
            child,
            socket,
            dir,
            store: true,
            seal,
        }
    }

    /// A client connection to this daemon.
    pub fn client(&self) -> CcsdClient {
        CcsdClient::connect(&self.socket, Duration::from_secs(10)).unwrap()
    }

    /// Stop the daemon and start a fresh one on the same socket. The fresh one holds no keys.
    pub fn restart(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket);
        assert!(!self.store, "a daemon with a store is not restarted here");
        self.child = Ccsd::spawn(&self.socket, false).0;
    }

    fn spawn(socket: &Path, store: bool) -> (Child, Option<Child>) {
        let uid = std::fs::metadata(socket.parent().unwrap()).unwrap().uid();
        let mut command = Command::new(ccsd_bin());
        command
            .arg("--socket")
            .arg(socket)
            .arg("--allow-uid")
            .arg(uid.to_string());
        let mut seal = None;
        if store {
            let dir = socket.parent().unwrap().join("store");
            let (child, flags) = seal_service(socket.parent().unwrap(), uid);
            seal = Some(child);
            command
                .arg("--store")
                .arg(&dir)
                .args(&flags)
                .arg("--create-store")
                .arg("--admin")
                .arg(uid.to_string());
        }
        let mut child = command
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !socket.exists() {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("ccsd exited: {status}");
            }
            assert!(started.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(10));
        }
        (child, seal)
    }
}

impl Drop for Ccsd {
    fn drop(&mut self) {
        for child in std::iter::once(&mut self.child).chain(self.seal.as_mut()) {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
