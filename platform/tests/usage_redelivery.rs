//! Usage held by a dead worker is redelivered and billed once; usage that keeps failing is surfaced.
//! Real Postgres, the real Platform binary, and melt-queue driven directly to play the dead worker. The
//! prices here are test prices. The scenario itself lives in `common::acceptance::redelivery`, where
//! `stage3_acceptance.rs` runs it against the `melt deploy` edge too.

mod common;

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use common::acceptance::redelivery::{replayed_usage_is_billed_once, PRICES_JSON};
use common::acceptance::{Db, Log, Target};
use melt_runtime::testpg::{TestPg, USER};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const DB: &str = "redelivery";

fn db_of(pg: &TestPg) -> Db {
    Db {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: pg.password.clone(),
        database: DB.into(),
    }
}

fn platform(pg: &TestPg) -> Command {
    let mut cmd = Command::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    );
    cmd.env("MELT_DB_HOST", pg.host)
        .env("MELT_DB_PORT", pg.port.to_string())
        .env("MELT_DB_USER", USER)
        .env("MELT_DB_CREDENTIALS", "ccsd-env-lower-security")
        .env("MELT_DB_PASSWORD", &pg.password)
        .env("MELT_DB_NAME", DB)
        .env(
            "PLATFORM_DB_TIMEOUT_SECS",
            melt_runtime::testpg::CLIENT_TIMEOUT.as_secs().to_string(),
        );
    cmd
}

fn ok(cmd: &mut Command) {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A running local Platform. Dropping it kills the process and removes its data directory.
struct Api {
    child: Child,
    target: Target,
    dir: std::path::PathBuf,
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn start_api(pg: &TestPg) -> Api {
    let dir = std::env::temp_dir().join(format!(
        "platform-redelivery-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let (mut child, port) = common::spawn_ready(
        platform(pg)
            .env("PLATFORM_TOKEN", TOKEN)
            .env("PLATFORM_DATA_DIR", &dir)
            .env("PLATFORM_QUEUE_SWEEP_SECS", "1")
            .stderr(Stdio::piped()),
    );
    let stderr = Arc::new(Mutex::new(String::new()));
    let sink = stderr.clone();
    let pipe = child.stderr.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(pipe).lines().map_while(Result::ok) {
            let mut s = sink.lock().unwrap();
            s.push_str(&line);
            s.push('\n');
        }
    });
    Api {
        child,
        target: Target {
            origin: format!("http://127.0.0.1:{port}"),
            ca: None,
            token: TOKEN.into(),
            db: Some(db_of(pg)),
            log: Log::Pipe(stderr),
        },
        dir,
    }
}

#[test]
fn a_dead_workers_usage_is_redelivered_and_billed_once_and_poison_is_surfaced() {
    let pg = melt_runtime::testpg::start();
    pg.psql(&format!("create database {DB}")).unwrap();
    ok(platform(&pg).arg("seed"));
    let prices = std::env::temp_dir().join(format!(
        "platform-redelivery-prices-{}.json",
        uuid::Uuid::new_v4()
    ));
    std::fs::write(&prices, PRICES_JSON).unwrap();
    ok(platform(&pg).arg("prices").arg("load").arg(&prices));
    let _ = std::fs::remove_file(&prices);

    // The Platform starts inside the scenario, after its dead workers are set up. Its handle is held here so
    // the process lives until the scenario ends.
    let mut running = Vec::new();
    replayed_usage_is_billed_once(&db_of(&pg), || {
        let api = start_api(&pg);
        let target = api.target.clone();
        running.push(api);
        target
    });
}
