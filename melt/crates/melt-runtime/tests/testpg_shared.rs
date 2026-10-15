//! One Postgres per test binary, and a fresh database for each test (feature melt-testpg-per-suite).
//!
//! This file is its own test binary, so the cluster in it is the only one, and `running()` counts are not shared with
//! the tests that start servers of their own (`tests/testpg.rs`).

use melt_runtime::testpg::shared;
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
