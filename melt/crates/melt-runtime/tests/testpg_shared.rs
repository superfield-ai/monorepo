//! One Postgres per test binary, and a fresh database for each test (feature melt-testpg-per-suite).
//!
//! This file is its own test binary, so the cluster in it is the only one, and `running()` counts are not shared with
//! the tests that start servers of their own (`tests/testpg.rs`).

use melt_runtime::testpg::{running, shared};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

fn count(db: &melt_runtime::testpg::TestDb) -> u64 {
    let mut c = db.connect();
    c.query("select count(*)::text from marks", &[])
        .unwrap()
        .rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap()
}

#[test]
fn two_tests_that_write_at_once_see_only_their_own_rows() {
    // Each thread stands for a test. Both write, both wait for the other to finish writing, then each counts.
    // A shared database would show 40 rows to each. This is the check that fails when two tests share a database.
    let barrier = Arc::new(Barrier::new(2));
    let threads: Vec<_> = (0..2)
        .map(|_| {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let db = shared().database();
                let mut c = db.connect();
                c.batch_execute("create table marks (n int)").unwrap();
                for n in 0..20 {
                    c.batch_execute(&format!("insert into marks values ({n})"))
                        .unwrap();
                }
                barrier.wait();
                count(&db)
            })
        })
        .collect();
    for t in threads {
        assert_eq!(t.join().unwrap(), 20, "a test saw another test's rows");
    }
}

#[test]
fn the_template_is_built_once_and_each_copy_is_apart() {
    static BUILT: AtomicUsize = AtomicUsize::new(0);
    let barrier = Arc::new(Barrier::new(6));
    let threads: Vec<_> = (0..6)
        .map(|i| {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let db = shared().database_from("marks-with-one-row", |c| {
                    BUILT.fetch_add(1, Ordering::SeqCst);
                    c.batch_execute("create table marks (n int); insert into marks values (0)")
                        .unwrap();
                });
                // Every copy starts from the template's one row, and a write stays in its own copy.
                assert_eq!(count(&db), 1, "a copy did not start from the template");
                db.connect()
                    .batch_execute(&format!("insert into marks values ({})", i + 1))
                    .unwrap();
                barrier.wait();
                count(&db)
            })
        })
        .collect();
    for t in threads {
        assert_eq!(t.join().unwrap(), 2, "a write reached another copy");
    }
    assert_eq!(
        BUILT.load(Ordering::SeqCst),
        1,
        "the template was built more than once"
    );
}

#[test]
fn a_dropped_database_is_gone_and_the_cluster_stays() {
    let db = shared().database();
    let name = db.name.clone();
    let listed = |name: &str| {
        let admin = shared().database();
        let n = admin
            .connect()
            .query(
                "select count(*)::text from pg_database where datname = $1",
                &[Some(name)],
            )
            .unwrap()
            .rows[0][0]
            .clone()
            .unwrap();
        n == "1"
    };
    assert!(listed(&name));
    drop(db);
    assert!(!listed(&name), "the database outlived its test");
}

#[test]
fn the_cluster_stops_when_the_process_exits() {
    // The helper test below starts the shared cluster in a child process that then exits.
    // Nothing may remain of that child's cluster.
    let me = std::env::current_exe().unwrap();
    let before = running();
    let out = std::process::Command::new(me)
        .args([
            "--exact",
            "child_starts_the_cluster",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("TESTPG_SHARED_CHILD", "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    match text
        .lines()
        .find_map(|l| l.split_once("POSTMASTER="))
        .map(|(_, p)| p.trim().to_string())
    {
        Some(pid) if pid != "container" => {
            let dir = format!("/proc/{pid}");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while std::path::Path::new(&dir).exists() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            assert!(
                !std::path::Path::new(&dir).exists(),
                "postmaster {pid} outlived the process that started it"
            );
        }
        Some(_) => {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while running() > before && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            assert_eq!(running(), before, "the child's container outlived it");
        }
        None => panic!("the child did not report a cluster: {text}"),
    }
}

/// Run only by `the_cluster_stops_when_the_process_exits`, in a child process.
#[test]
fn child_starts_the_cluster() {
    if std::env::var_os("TESTPG_SHARED_CHILD").is_none() {
        return;
    }
    let db = shared().database();
    db.connect().batch_execute("select 1").unwrap();
    match shared().process_id() {
        Some(pid) => println!("POSTMASTER={pid}"),
        None => println!("POSTMASTER=container"),
    }
}
