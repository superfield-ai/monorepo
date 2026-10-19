//! A second flowd process on the same durable store must be refused by the
//! store itself, not only by the socket bind.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use flowd_authority::{DurableConfig, DurableError, DurableStore};
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const HELPER_ENV: &str = "STORE_LIFETIME_LOCK_HELPER_DIR";

/// Spawning a child duplicates every open fd until `exec` closes the
/// `O_CLOEXEC` ones, which briefly extends any flock held in this process.
/// Tests that spawn and tests that check in-process release must not overlap.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Helper body: when spawned by `second_process_is_refused_until_first_exits`
/// it opens the store, reports, and holds the lock until stdin closes or it
/// is killed. As an ordinary test it is a no-op.
#[test]
fn helper_hold_lock() {
    let Ok(dir) = std::env::var(HELPER_ENV) else {
        return;
    };
    let store = DurableStore::open(&dir, "holder", DurableConfig::default()).unwrap();
    // Signal readiness through the filesystem: the libtest harness may buffer
    // stdout when it is a pipe, so a printed marker is not reliable.
    std::fs::write(ready_marker(std::path::Path::new(&dir)), b"ready").unwrap();
    let mut sink = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut sink);
    drop(store);
}

fn ready_marker(dir: &std::path::Path) -> std::path::PathBuf {
    dir.with_extension("ready")
}

fn spawn_holder(dir: &std::path::Path) -> std::process::Child {
    let exe = std::env::current_exe().unwrap();
    let mut child = Command::new(exe)
        .args(["--exact", "helper_hold_lock", "--test-threads=1"])
        .env(HELPER_ENV, dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let marker = ready_marker(dir);
    let deadline = Instant::now() + Duration::from_secs(60);
    while !marker.exists() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("holder process exited ({status}) before taking the lock");
        }
        assert!(
            Instant::now() < deadline,
            "holder process did not take the lock within 60s"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    child
}

fn assert_locked(result: Result<DurableStore, DurableError>) {
    match result {
        Err(DurableError::StoreLocked { path }) => {
            assert!(
                path.ends_with("store.lock"),
                "unexpected lock path {path:?}"
            );
        }
        Err(other) => panic!("expected StoreLocked, got {other}"),
        Ok(_) => panic!("second open must fail while the lock is held"),
    }
}

#[test]
fn second_process_is_refused_until_first_exits() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("store");
    std::fs::create_dir_all(&dir).unwrap();

    // First opener is a separate process holding the lock.
    let mut holder = spawn_holder(&dir);

    // Second opener (this process) is refused with a named error.
    assert_locked(DurableStore::open(&dir, "second", DurableConfig::default()));
    assert_locked(DurableStore::create_or_open(
        &dir,
        "second",
        DurableConfig::default(),
    ));

    // Simulate a crash: kill the holder without a clean shutdown. The stale
    // lock file remains on disk, yet the kernel has released the flock.
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert!(dir.join("store.lock").exists());

    let third = DurableStore::open(&dir, "third", DurableConfig::default());
    assert!(third.is_ok(), "open after holder death failed: {third:?}");
}

#[test]
fn clean_drop_releases_lock_in_process() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let first = DurableStore::create_or_open(dir, "first", DurableConfig::default()).unwrap();
    let clone = first.clone();
    assert_locked(DurableStore::open(dir, "second", DurableConfig::default()));

    // Lock survives until the last clone goes away.
    drop(first);
    assert_locked(DurableStore::open(dir, "second", DurableConfig::default()));
    drop(clone);

    DurableStore::open(dir, "third", DurableConfig::default()).unwrap();
}

#[test]
fn in_memory_stores_never_contend() {
    let a = DurableStore::new_in_memory("a", DurableConfig::default()).unwrap();
    let b = DurableStore::new_in_memory("b", DurableConfig::default()).unwrap();
    assert_ne!(a.storage_dir(), b.storage_dir());
}
