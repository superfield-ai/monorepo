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
    static BIN: OnceLock<PathBuf> = OnceLock::new();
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
                "--message-format=json",
            ])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .stderr(Stdio::inherit())
            .output()
            .expect("run cargo build for ccsd");
        assert!(out.status.success(), "cargo build -p ccsd-core failed");
        let stdout = String::from_utf8(out.stdout).unwrap();
        PathBuf::from(
            stdout
                .lines()
                .filter_map(|l| l.split("\"executable\":\"").nth(1))
                .filter_map(|r| r.split('"').next())
                .find(|p| p.ends_with("/ccsd"))
                .expect("cargo reported no ccsd executable"),
        )
    })
}

pub struct Ccsd {
    child: Child,
    pub socket: PathBuf,
    dir: PathBuf,
    store: bool,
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
        let child = Ccsd::spawn(&socket, false);
        Ccsd {
            child,
            socket,
            dir,
            store: false,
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
        let child = Ccsd::spawn(&socket, true);
        Ccsd {
            child,
            socket,
            dir,
            store: true,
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
        self.child = Ccsd::spawn(&self.socket, false);
    }

    fn spawn(socket: &Path, store: bool) -> Child {
        let uid = std::fs::metadata(socket.parent().unwrap()).unwrap().uid();
        let mut command = Command::new(ccsd_bin());
        command
            .arg("--socket")
            .arg(socket)
            .arg("--allow-uid")
            .arg(uid.to_string());
        if store {
            let dir = socket.parent().unwrap().join("store");
            command
                .args(["--dev-software-seal", "--store"])
                .arg(&dir)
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
        child
    }
}

impl Drop for Ccsd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
