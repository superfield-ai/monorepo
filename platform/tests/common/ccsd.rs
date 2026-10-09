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
        let child = Ccsd::spawn(&socket);
        Ccsd { child, socket, dir }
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
        self.child = Ccsd::spawn(&self.socket);
    }

    fn spawn(socket: &Path) -> Child {
        let uid = std::fs::metadata(socket.parent().unwrap()).unwrap().uid();
        let mut child = Command::new(ccsd_bin())
            .arg("--socket")
            .arg(socket)
            .arg("--allow-uid")
            .arg(uid.to_string())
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
