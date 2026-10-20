//! The shared cluster stops when the process that started it exits.
//!
//! This is its own test binary, and its test never starts a cluster itself. Where tests run as root, a process holds
//! the runtime root's lock for its whole life and a second process on the same root waits for the first
//! (`testrt`). A parent that held the lock while it waited for a child that needs it would wait forever, so the
//! parent here only runs the child and then looks.

use melt_runtime::testpg::sweep_orphans;
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long the child gets. It starts a cluster, so this is generous. A child that is stuck fails the test by name.
const CHILD_LIMIT: Duration = Duration::from_secs(180);

fn read_all(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = pipe.read_to_string(&mut text);
        text
    })
}

#[test]
fn the_cluster_stops_when_the_process_exits() {
    let me = std::env::current_exe().unwrap();
    let mut child = Command::new(me)
        .args([
            "--exact",
            "child_starts_the_cluster",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("TESTPG_SHARED_CHILD", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let out = read_all(child.stdout.take().unwrap());
    let err = read_all(child.stderr.take().unwrap());
    let deadline = Instant::now() + CHILD_LIMIT;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "the child process that starts the shared cluster did not exit within {CHILD_LIMIT:?}. It is most likely \
                 waiting for a lock this process holds, or stuck stopping the cluster.\nstdout: {}\nstderr: {}",
                out.join().unwrap_or_default(),
                err.join().unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let (text, errtext) = (out.join().unwrap(), err.join().unwrap());
    assert!(status.success(), "{text}{errtext}");
    match text
        .lines()
        .find_map(|l| l.split_once("POSTMASTER="))
        .map(|(_, p)| p.trim().to_string())
    {
        // A plain process: the postmaster must be gone.
        Some(pid) if pid != "container" => {
            let dir = format!("/proc/{pid}");
            let deadline = Instant::now() + Duration::from_secs(30);
            while std::path::Path::new(&dir).exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
            }
            assert!(
                !std::path::Path::new(&dir).exists(),
                "postmaster {pid} outlived the process that started it"
            );
        }
        // A container: opening the runtime root sweeps what a dead process left. The child stopped its own, so there
        // is nothing to sweep.
        Some(_) => assert_eq!(
            sweep_orphans(),
            0,
            "the child's container outlived it and had to be swept"
        ),
        None => panic!("the child did not report a cluster: {text}{errtext}"),
    }
}

/// Run only by `the_cluster_stops_when_the_process_exits`, in a child process.
#[test]
fn child_starts_the_cluster() {
    if std::env::var_os("TESTPG_SHARED_CHILD").is_none() {
        return;
    }
    let db = melt_runtime::testpg::shared().database();
    db.connect().batch_execute("select 1").unwrap();
    match melt_runtime::testpg::shared().process_id() {
        Some(pid) => println!("POSTMASTER={pid}"),
        None => println!("POSTMASTER=container"),
    }
}
