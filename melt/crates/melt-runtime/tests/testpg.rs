use melt_runtime::testpg::{running, sweep_orphans};
use std::net::TcpStream;
use std::os::unix::fs::MetadataExt;
use std::sync::{Mutex, MutexGuard};

/// The tests share one runtime, and `running()` counts every container in it. They take turns, so one test's
/// count never includes another's container.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn alone() -> MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner())
}

#[test]
fn starts_answers_and_cleans_up() {
    let _alone = alone();
    // Opens the shared runtime, which removes what a dead process left. Nothing of this process runs yet.
    sweep_orphans();
    let before = running();
    let pg = melt_runtime::testpg::start();
    assert_eq!(pg.psql("select 1+1").unwrap(), "2");
    assert!(pg.port > 1024);
    let port = pg.port;
    assert_eq!(running(), before + 1);
    drop(pg);
    assert_eq!(running(), before, "container must be gone after drop");
    assert!(
        TcpStream::connect(("127.0.0.1", port)).is_err(),
        "the published port must close with the container"
    );
}

#[test]
fn answers_select_version() {
    // Also the check run in a container as a uid with no passwd entry (docs/design/runtime.md, "Test services
    // without root"): initdb and postgres must find the uid through the image's libnss_wrapper.
    let _alone = alone();
    let pg = melt_runtime::testpg::start();
    let v = pg.psql("select version()").unwrap();
    assert!(v.starts_with("PostgreSQL 16"), "{v}");
}

#[test]
fn two_servers_run_at_once_and_stay_apart() {
    let _alone = alone();
    let a = melt_runtime::testpg::start();
    let b = melt_runtime::testpg::start();
    assert_ne!(a.port, b.port);
    a.psql("create database only_in_a").unwrap();
    assert_eq!(
        a.psql("select count(*) from pg_database where datname = 'only_in_a'")
            .unwrap(),
        "1"
    );
    assert_eq!(
        b.psql("select count(*) from pg_database where datname = 'only_in_a'")
            .unwrap(),
        "0"
    );
}

#[test]
fn tls_can_be_turned_on_in_the_container() {
    let _alone = alone();
    let pg = melt_runtime::testpg::start();
    let ca = pg.enable_tls().unwrap();
    assert!(ca.contains("BEGIN CERTIFICATE"));
    assert_eq!(pg.psql("show ssl").unwrap(), "on");
}

#[test]
fn mail_server_runs_on_the_launcher_too() {
    let _alone = alone();
    let mail = melt_runtime::testmail::start();
    mail.send("launcher", "hello").unwrap();
    assert_ne!(mail.imap_port, mail.smtp_port);
}

/// The tier is reported by the instance, not guessed from the uid: a plain process for any non-root user,
/// a container for root.
#[test]
fn reports_its_tier() {
    let _alone = alone();
    let pg = melt_runtime::testpg::start();
    let root = std::fs::metadata("/proc/self").unwrap().uid() == 0;
    let want = if root {
        melt_runtime::testpg::TestTier::Container
    } else {
        melt_runtime::testpg::TestTier::PlainProcess
    };
    assert_eq!(pg.tier(), want);
    // The tier line says how cgroup confinement is applied. A plain process has some, or the test stack refused to start.
    if !root {
        let how = pg
            .confinement()
            .expect("a plain process reports its confinement");
        eprintln!("testpg tier: {} ({how})", pg.tier());
        assert_ne!(how, melt_runtime::testpg::Confinement::None);
    }
}

/// The System V shared memory segments that process `pid` created and that still exist on this host.
fn sysv_segments_created_by(pid: u32) -> usize {
    let text = std::fs::read_to_string("/proc/sysvipc/shm").unwrap_or_default();
    // Columns: key shmid perms size cpid lpid nattch uid gid ...
    text.lines()
        .skip(1)
        .filter(|l| {
            l.split_whitespace()
                .nth(4)
                .and_then(|c| c.parse::<u32>().ok())
                == Some(pid)
        })
        .count()
}

#[test]
fn a_dropped_server_leaves_no_system_v_shared_memory_behind() {
    let _alone = alone();
    for _ in 0..2 {
        let pg = melt_runtime::testpg::start();
        assert_eq!(pg.psql("select 1").unwrap(), "1");
        let Some(pid) = pg.process_id() else {
            // A container has its own IPC namespace, which the kernel removes with the container.
            return;
        };
        assert!(
            sysv_segments_created_by(pid) > 0,
            "the postmaster holds a segment while it runs"
        );
        drop(pg);
        assert_eq!(
            sysv_segments_created_by(pid),
            0,
            "a stopped postmaster must leave none of its segments behind"
        );
    }
}

#[test]
fn a_cluster_starts_with_the_generous_statement_timeout_and_the_client_waits_longer() {
    use melt_runtime::testpg::{CLIENT_TIMEOUT, STATEMENT_TIMEOUT};
    let _alone = alone();
    let pg = melt_runtime::testpg::start();
    assert_eq!(pg.psql("show statement_timeout").unwrap(), "5min");
    assert_eq!(STATEMENT_TIMEOUT.as_secs(), 300);
    assert!(
        CLIENT_TIMEOUT > STATEMENT_TIMEOUT,
        "the client must wait longer than the server, or a slow statement ends in EAGAIN"
    );
}

fn options_with(
    pg: &melt_runtime::testpg::TestPg,
    timeout: std::time::Duration,
) -> melt_pg::ConnectOptions {
    melt_pg::ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: melt_runtime::testpg::USER.into(),
        password: melt_core::Redacted::new(pg.password.clone()),
        database: melt_runtime::testpg::DATABASE.into(),
        timeout: Some(timeout),
        statement_timeout: None,
    }
}

#[test]
fn a_statement_over_the_statement_timeout_fails_with_postgres_own_named_error() {
    use melt_runtime::testpg::CLIENT_TIMEOUT;
    let _alone = alone();
    let pg = melt_runtime::testpg::start();
    let mut c = melt_pg::Connection::connect(&options_with(&pg, CLIENT_TIMEOUT)).unwrap();
    // The session shortens the cluster's limit so that the test does not wait five minutes.
    let err = c
        .batch_execute("set statement_timeout = '1s'; select pg_sleep(5)")
        .expect_err("the statement outlives the limit");
    let text = format!("{err:?}");
    assert!(
        text.contains("statement timeout"),
        "Postgres should name the cause, got: {text}"
    );
    assert!(
        !text.contains("WouldBlock") && !text.contains("temporarily unavailable"),
        "the failure must not be the client's EAGAIN: {text}"
    );
}

#[test]
fn a_client_that_gives_up_before_the_server_ends_with_eagain_which_names_nothing() {
    // The defeat run for the test above: this is the failure the hang guard replaced. A client timeout below the
    // statement's time ends in the socket's EAGAIN, not in an error that says what happened.
    let _alone = alone();
    let pg = melt_runtime::testpg::start();
    let mut c = melt_pg::Connection::connect(&options_with(&pg, std::time::Duration::from_secs(1)))
        .unwrap();
    let err = c
        .batch_execute("select pg_sleep(5)")
        .expect_err("the client gives up first");
    let text = format!("{err:?}");
    assert!(
        text.contains("WouldBlock") || text.contains("temporarily unavailable"),
        "expected the client's EAGAIN, got: {text}"
    );
}
