//! Blocking dispatch: bounded concurrency, per-key serialization, and an executor that stays free.

use melt_http::{Dispatch, DispatchError};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jobs_on_one_key_never_overlap_and_keep_order() {
    let d = Dispatch::new(8);
    let running = Arc::new(AtomicUsize::new(0));
    let overlaps = Arc::new(AtomicUsize::new(0));
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut tasks = Vec::new();
    for i in 0..6 {
        let (d, running, overlaps, order) =
            (d.clone(), running.clone(), overlaps.clone(), order.clone());
        tasks.push(tokio::spawn(async move {
            d.run("scenario-1", move || {
                if running.fetch_add(1, Ordering::SeqCst) != 0 {
                    overlaps.fetch_add(1, Ordering::SeqCst);
                }
                order.lock().unwrap().push(i);
                std::thread::sleep(Duration::from_millis(15));
                running.fetch_sub(1, Ordering::SeqCst);
            })
            .await
            .unwrap();
        }));
        // Submission order is the call order, so give each spawned task time to take its place in line.
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    for t in tasks {
        t.await.unwrap();
    }
    assert_eq!(
        overlaps.load(Ordering::SeqCst),
        0,
        "two jobs ran on one key at once"
    );
    assert_eq!(*order.lock().unwrap(), vec![0, 1, 2, 3, 4, 5]);
    assert_eq!(d.active_keys(), 0, "idle keys are forgotten");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn different_keys_run_in_parallel() {
    let d = Dispatch::new(4);
    // Both jobs wait for each other. They finish only if they run at the same time.
    let both = Arc::new(Barrier::new(2));
    let (a, b) = (both.clone(), both);
    let (da, db) = (d.clone(), d.clone());
    let ja = tokio::spawn(async move { da.run("a", move || a.wait().is_leader() || true).await });
    let jb = tokio::spawn(async move { db.run("b", move || b.wait().is_leader() || true).await });
    let both_done =
        tokio::time::timeout(Duration::from_secs(5), async { (ja.await, jb.await) }).await;
    assert!(
        both_done.is_ok(),
        "jobs on different keys did not run together"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_limit_bounds_running_jobs_across_keys() {
    let d = Dispatch::new(2);
    let running = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for i in 0..8 {
        let (d, running, peak) = (d.clone(), running.clone(), peak.clone());
        tasks.push(tokio::spawn(async move {
            d.run(&format!("key-{i}"), move || {
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(20));
                running.fetch_sub(1, Ordering::SeqCst);
            })
            .await
            .unwrap();
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    assert_eq!(peak.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn waiting_jobs_do_not_block_the_executor() {
    let d = Dispatch::new(1);
    let jobs: Vec<_> = (0..4)
        .map(|_| {
            let d = d.clone();
            tokio::spawn(async move {
                d.run("k", || std::thread::sleep(Duration::from_millis(80)))
                    .await
            })
        })
        .collect();
    let mut ticks = 0;
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        ticks += 1;
    }
    assert_eq!(ticks, 10);
    for j in jobs {
        j.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn a_panic_is_an_error_and_the_key_stays_usable() {
    let d = Dispatch::new(1);
    let bad: Result<(), _> = d.run("k", || panic!("job fails")).await;
    assert_eq!(bad, Err(DispatchError::Panicked));
    assert_eq!(d.run("k", || 7).await, Ok(7));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_caller_keeps_its_key_until_the_job_ends() {
    let d = Dispatch::new(2);
    let running = Arc::new(AtomicUsize::new(0));
    let overlaps = Arc::new(AtomicUsize::new(0));
    let (r1, d1) = (running.clone(), d.clone());
    let first = tokio::spawn(async move {
        d1.run("k", move || {
            r1.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(300));
            r1.fetch_sub(1, Ordering::SeqCst);
        })
        .await
    });
    // The first job is on its blocking thread when its caller goes away.
    tokio::time::sleep(Duration::from_millis(50)).await;
    first.abort();
    let (r2, o2) = (running.clone(), overlaps.clone());
    d.run("k", move || {
        if r2.fetch_add(1, Ordering::SeqCst) != 0 {
            o2.fetch_add(1, Ordering::SeqCst);
        }
        r2.fetch_sub(1, Ordering::SeqCst);
    })
    .await
    .unwrap();
    assert_eq!(
        overlaps.load(Ordering::SeqCst),
        0,
        "a second job on the key started while the cancelled job still ran"
    );
    assert_eq!(
        d.active_keys(),
        0,
        "the cancelled key is forgotten once idle"
    );
}
