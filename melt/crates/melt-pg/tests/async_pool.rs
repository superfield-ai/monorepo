//! `Pool::get_async` waits on the blocking thread pool, so a one-worker runtime keeps running.

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Pool};
use std::time::{Duration, Instant};

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn many_concurrent_gets_do_not_block_the_executor() {
    let pg = melt_runtime::testpg::start();
    let pool = Pool::new(
        ConnectOptions {
            host: pg.host.into(),
            port: pg.port,
            user: "postgres".into(),
            password: Redacted::new(pg.password.clone()),
            database: "postgres".into(),
            timeout: Some(Duration::from_secs(30)),
        },
        1,
    );
    let held = pool.get(Duration::from_secs(1)).unwrap();
    // Eight tasks wait for the only connection. If a wait parked the single worker, the ticker would stall.
    let waiters: Vec<_> = (0..8)
        .map(|_| {
            let p = pool.clone();
            tokio::spawn(async move { p.get_async(Duration::from_secs(10)).await.map(|_| ()) })
        })
        .collect();
    let started = Instant::now();
    let mut ticks = 0;
    while started.elapsed() < Duration::from_millis(300) {
        tokio::time::sleep(Duration::from_millis(20)).await;
        ticks += 1;
    }
    assert!(ticks >= 8, "executor stalled: {ticks} ticks");
    drop(held);
    for w in waiters {
        w.await.unwrap().unwrap();
    }
}
