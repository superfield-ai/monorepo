//! `superfield-platform prices load`: the operator path that puts a price version in force, against a
//! real Postgres. The prices here are test prices. Production prices are an owner decision.

use std::process::{Command, Output};

use melt_runtime::testpg::{TestPg, USER};

fn platform(pg: &TestPg, db: &str, args: &[&str]) -> Output {
    Command::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    )
    .args(args)
    .env("MELT_DB_HOST", pg.host)
    .env("MELT_DB_PORT", pg.port.to_string())
    .env("MELT_DB_USER", USER)
    .env("MELT_DB_CREDENTIALS", "ccsd-env-lower-security")
    .env("MELT_DB_PASSWORD", &pg.password)
    .env("MELT_DB_NAME", db)
    .env(
        "PLATFORM_DB_TIMEOUT_SECS",
        melt_runtime::testpg::CLIENT_TIMEOUT.as_secs().to_string(),
    )
    .output()
    .unwrap()
}

fn file(dir: &std::path::Path, name: &str, text: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, text).unwrap();
    path.display().to_string()
}

#[test]
fn an_operator_loads_metered_prices_and_a_recurring_price_is_refused() {
    let pg = melt_runtime::testpg::start();
    pg.psql("create database prices").unwrap();
    let dir = std::env::temp_dir().join(format!(
        "platform-prices-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let v1 = file(
        &dir,
        "v1.json",
        r#"{"version":1,"currency":"USD","prices":[{"service":"dave","unit":"reply","unit_price_minor":3}]}"#,
    );

    // An unseeded database is refused before anything is written.
    let out = platform(&pg, "prices", &["prices", "load", &v1]);
    assert!(!out.status.success());

    assert!(platform(&pg, "prices", &["seed"]).status.success());
    let out = platform(&pg, "prices", &["prices", "load", &v1]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("price version 1"));

    // The same version again, and a subscription, are refused.
    assert!(!platform(&pg, "prices", &["prices", "load", &v1])
        .status
        .success());
    let monthly = file(
        &dir,
        "monthly.json",
        r#"{"version":2,"currency":"USD","prices":[{"service":"pro","unit":"seat","unit_price_minor":2000,"interval":"month"}]}"#,
    );
    let out = platform(&pg, "prices", &["prices", "load", &monthly]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("no period, interval, or recurring charge"),
        "{err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
