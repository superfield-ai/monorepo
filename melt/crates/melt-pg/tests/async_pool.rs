//! `Pool::get_async` waits on the blocking thread pool, so a one-thread runtime keeps running.

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Pool};
use melt_runtime::testpg::{CLIENT_TIMEOUT, DATABASE, USER};
use std::time::{Duration, Instant};

#[tokio::test(flavor = "current_thread")]
async fn many_concurrent_gets_do_not_block_the_executor() {
    let pg = melt_runtime::testpg::start();
    let pool = Pool::new(
        ConnectOptions {
            host: pg.host.into(),
            port: pg.port,
            user: USER.into(),
            password: Redacted::new(pg.password.clone()),
            database: DATABASE.into(),
            timeout: Some(CLIENT_TIMEOUT),
            statement_timeout: None,
        },
        1,
    );
    let held = pool.get(Duration::from_secs(1)).unwrap();
    // Eight tasks wait for the only connection. The runtime has one thread, so a wait that parked it would stall the
    // ticker below and every waiter would time out before `held` is dropped.
    let waiters: Vec<_> = (0..8)
        .map(|_| {
            let p = pool.clone();
            tokio::spawn(async move { p.get_async(Duration::from_secs(10)).await.map(|_| ()) })
        })
        .collect();
    // Ten 10 ms ticks. A parked thread would hold the ticker for a waiter's whole 10 s deadline, so the bound is loose
    // enough for a loaded host and still far below one stall.
    let started = Instant::now();
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let took = started.elapsed();
    assert!(
        took < Duration::from_secs(5),
        "executor stalled: ten ticks took {took:?}"
    );
    drop(held);
    for w in waiters {
        w.await.unwrap().unwrap();
    }
}
