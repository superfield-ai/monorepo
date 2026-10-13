use melt_runtime::testpg::{running, sweep_orphans};
use std::net::TcpStream;

#[test]
fn starts_answers_and_cleans_up() {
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
fn two_servers_run_at_once_and_stay_apart() {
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
    let pg = melt_runtime::testpg::start();
    let ca = pg.enable_tls().unwrap();
    assert!(ca.contains("BEGIN CERTIFICATE"));
    assert_eq!(pg.psql("show ssl").unwrap(), "on");
}

#[test]
fn mail_server_runs_on_the_launcher_too() {
    let mail = melt_runtime::testmail::start();
    mail.send("launcher", "hello").unwrap();
    assert_ne!(mail.imap_port, mail.smtp_port);
}
