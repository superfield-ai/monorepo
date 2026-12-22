//! TLS against real Postgres containers. A server with a fresh self-signed certificate is the trusted one, and a second
//! server with a different certificate stands in for an impostor.

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection, PgError, Pool, TlsConfig, TlsError};
use melt_runtime::testpg::{start, TestPg, DATABASE, USER};
use std::time::Duration;

fn opts(pg: &TestPg) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: Redacted::new(pg.password.clone()),
        database: DATABASE.into(),
        timeout: Some(Duration::from_secs(20)),
        statement_timeout: None,
    }
}

fn ssl_in_use(c: &mut Connection) -> String {
    c.query(
        "select coalesce((select ssl::text from pg_stat_ssl where pid = pg_backend_pid()), 'none')",
        &[],
    )
    .unwrap()
    .rows[0][0]
        .clone()
        .unwrap()
}

#[test]
fn a_verified_tls_connection_works_for_queries_pools_large_payloads_timeouts_and_notifications() {
    let tls_pg = start();
    let ca = tls_pg.enable_tls().unwrap();
    let plain_pg = start();
    let tls = TlsConfig::from_ca_pem(ca.as_bytes()).unwrap();

    // The session is encrypted, and a plain session to the same server is not.
    let mut c = Connection::connect_tls(&opts(&tls_pg), &tls).unwrap();
    assert_eq!(ssl_in_use(&mut c), "true");
    assert_eq!(
        ssl_in_use(&mut Connection::connect(&opts(&tls_pg)).unwrap()),
        "false"
    );

    // Large values in both directions survive the record layer.
    let big = c
        .query("select length(repeat('x', 600000))::text", &[])
        .unwrap();
    assert_eq!(big.rows[0][0].as_deref(), Some("600000"));
    let payload = "y".repeat(300_000);
    let echoed = c
        .query("select length($1)::text", &[Some(&payload)])
        .unwrap();
    assert_eq!(echoed.rows[0][0].as_deref(), Some("300000"));

    // The certificate must match the name asked for. It names 127.0.0.1 and localhost, and nothing else.
    assert!(
        Connection::connect_tls(&opts(&tls_pg), &tls.clone().with_server_name("localhost")).is_ok()
    );
    let wrong_name = Connection::connect_tls(
        &opts(&tls_pg),
        &tls.clone().with_server_name("db.example.com"),
    );
    assert!(
        matches!(&wrong_name, Err(PgError::Io(_)) | Err(PgError::Tls(_))),
        "a name the certificate does not carry: {:?}",
        wrong_name.err()
    );
    let bad_name =
        Connection::connect_tls(&opts(&tls_pg), &tls.clone().with_server_name("not a name!"));
    assert!(matches!(bad_name, Err(PgError::Tls(_))));

    // A server with no TLS is refused, and there is no fall back to plain text.
    match Connection::connect_tls(&opts(&plain_pg), &tls) {
        Err(PgError::Tls(m)) => assert!(m.contains("does not offer TLS"), "{m}"),
        other => panic!("expected a TLS refusal, got {:?}", other.err()),
    }

    // Pools verify too.
    let pool = Pool::with_tls(opts(&tls_pg), tls.clone(), 2);
    let mut p = pool.get(Duration::from_secs(10)).unwrap();
    assert_eq!(ssl_in_use(&mut p), "true");
    drop(p);
    let plain_pool = Pool::with_tls(opts(&plain_pg), tls.clone(), 1);
    assert!(plain_pool.get(Duration::from_secs(2)).is_err());

    // The read timeout still applies through the TLS layer.
    let mut fast = opts(&tls_pg);
    fast.timeout = Some(Duration::from_secs(1));
    let mut slow = Connection::connect_tls(&fast, &tls).unwrap();
    let started = std::time::Instant::now();
    let e = slow
        .query("select pg_sleep(6)", &[])
        .expect_err("a timeout");
    assert!(matches!(e, PgError::Io(_)), "{e}");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(slow.is_broken());

    // Notifications arrive over TLS.
    let mut listener = Connection::connect_tls(&opts(&tls_pg), &tls).unwrap();
    listener.batch_execute("listen chan").unwrap();
    let mut sender = Connection::connect_tls(&opts(&tls_pg), &tls).unwrap();
    sender.batch_execute("notify chan, 'hello'").unwrap();
    let n = listener
        .wait_notification(Duration::from_secs(10))
        .unwrap()
        .expect("a notification");
    assert_eq!(n.payload, "hello");
    assert!(
        listener
            .wait_notification(Duration::from_millis(200))
            .unwrap()
            .is_none(),
        "and a quiet wait times out cleanly"
    );
}

#[test]
fn a_reused_connection_still_waits_for_a_slow_answer() {
    let pg = start();
    let ca = pg.enable_tls().unwrap();
    let tls = TlsConfig::from_ca_pem(ca.as_bytes()).unwrap();
    let pool = Pool::with_tls(opts(&pg), tls, 1);
    let wait = Duration::from_secs(20);
    let pid = |c: &mut Connection| {
        c.query("select pg_backend_pid()::text", &[]).unwrap().rows[0][0].clone()
    };
    let mut first = pool.get(wait).unwrap();
    assert_eq!(ssl_in_use(&mut first), "true");
    let opened = pid(&mut first);
    drop(first);
    let mut again = pool.get(wait).unwrap();
    // The server cannot answer before 300 ms, so a socket left nonblocking fails here.
    again.query("select pg_sleep(0.3)", &[]).unwrap();
    assert_eq!(pid(&mut again), opened, "the same connection");
}

#[test]
fn a_server_whose_certificate_is_not_signed_by_the_trusted_authority_is_refused() {
    let real = start();
    let real_ca = real.enable_tls().unwrap();
    let impostor = start();
    let _ = impostor.enable_tls().unwrap();
    let tls = TlsConfig::from_ca_pem(real_ca.as_bytes()).unwrap();
    assert!(
        Connection::connect_tls(&opts(&real), &tls).is_ok(),
        "positive control"
    );
    let e = Connection::connect_tls(&opts(&impostor), &tls)
        .err()
        .expect("an impostor is refused");
    assert!(
        matches!(e, PgError::Io(_) | PgError::Tls(_) | PgError::Closed),
        "{e}"
    );
    // Neither password was sent to the impostor: the handshake failed before startup.
    assert!(!e.to_string().contains(&impostor.password));
}

#[test]
fn a_certificate_authority_must_be_real_pem_with_at_least_one_certificate() {
    for (label, pem) in [
        ("empty", ""),
        ("text", "this is not a certificate"),
        (
            "a key, not a certificate",
            "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n",
        ),
        (
            "a certificate with damaged contents",
            "-----BEGIN CERTIFICATE-----\nnot base64 !!!\n-----END CERTIFICATE-----\n",
        ),
    ] {
        assert!(
            matches!(
                TlsConfig::from_ca_pem(pem.as_bytes()),
                Err(TlsError::BadCa(_))
            ),
            "{label}"
        );
    }
}

#[test]
fn a_trusted_certificate_can_be_loaded_alongside_extra_text() {
    let pg = start();
    let ca = pg.enable_tls().unwrap();
    let with_noise = format!("# our private ca\n\n{ca}\n# end\n");
    let tls = TlsConfig::from_ca_pem(with_noise.as_bytes()).unwrap();
    assert!(Connection::connect_tls(&opts(&pg), &tls).is_ok());
    assert!(
        format!("{tls:?}").contains("TlsConfig"),
        "the config prints without secrets"
    );
}

#[test]
fn a_pipeline_over_tls_survives_a_refused_statement_and_outgrows_the_socket_buffers() {
    let pg = start();
    let ca = pg.enable_tls().unwrap();
    let tls = TlsConfig::from_ca_pem(ca.as_bytes()).unwrap();
    let mut c = Connection::connect_tls(&opts(&pg), &tls).unwrap();

    let results = c
        .query_pipelined("select $1::int", &[[Some("1")], [Some("no")], [Some("3")]])
        .unwrap();
    assert_eq!(
        results[0].as_ref().unwrap().rows[0][0].as_deref(),
        Some("1")
    );
    assert_eq!(results[1].as_ref().unwrap_err().sqlstate(), Some("22P02"));
    assert_eq!(
        results[2].as_ref().unwrap().rows[0][0].as_deref(),
        Some("3")
    );

    // 1000 is melt-data's `MAX_READ_MANY`. Requests and refusals each carry the 16 KiB value.
    let big = "x".repeat(16 * 1024);
    let rows = vec![[Some(big.as_str())]; 1000];
    let results = c.query_pipelined("select $1::int", &rows).unwrap();
    assert_eq!(results.len(), 1000);
    assert!(results
        .iter()
        .all(|r| r.as_ref().is_err_and(|e| e.sqlstate() == Some("22P02"))));
    // The connection is usable, and blocking again.
    assert_eq!(ssl_in_use(&mut c), "true");
}
