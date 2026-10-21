//! `melt-collector`: the dev loop's OTLP/HTTP collector. See `docs/loop-collector.md`.
//!
//!   melt-collector seed    run the `episodes` DDL and grants as the admin, then exit
//!   melt-collector serve   receive OTLP and prune on the schedule until the process is stopped
//!   melt-collector prune   prune once and exit
//!   melt-collector rebuild-rollups   recompute the error rollups from the raw rows and exit
//!
//! Every setting comes from the environment. Output is one JSON object per line on stdout.

use anomaly::conventions::Resource;
use melt_core::Config;
use melt_telemetry::collector::{
    cutoff, db_options, seed, Collector, CollectorConfig, APP_ROLE_KEY, CREDENTIALS_FILE_KEY,
};
use melt_telemetry::logline::{LogLine, Severity};
use melt_telemetry::store::Store;
use serde_json::{json, Value};
use std::process::ExitCode;

/// The collector is a system service: no tenant of its own, and no span is active when it logs.
fn resource() -> Resource {
    Resource::new(
        "melt-collector",
        env!("CARGO_PKG_VERSION"),
        "system",
        "melt",
    )
}

fn line(event: &str, fields: &[(&str, Value)]) {
    let log = fields
        .iter()
        .fold(LogLine::new(Severity::Info, event), |l, (k, v)| {
            l.field(k, v.clone())
        });
    println!("{}", log.build(&resource()));
}

#[track_caller]
fn fail(message: &str) -> ExitCode {
    let log = LogLine::error(
        "collector.failed",
        anomaly::code_function!(),
        "melt_collector::Error",
        message,
    );
    println!("{}", log.build(&resource()));
    ExitCode::from(2)
}

fn read_file(path: &str) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let config = Config::from_env();
    match args.first().map(String::as_str) {
        Some("seed") if args.len() == 1 => {
            let admin = match db_options(&config) {
                Ok(o) => o,
                Err(e) => return fail(&e),
            };
            let role = match config.require(APP_ROLE_KEY) {
                Ok(r) => r.to_string(),
                Err(e) => return fail(&e.to_string()),
            };
            match seed(&admin, &role) {
                Ok(()) => {
                    line("seeded", &[("app_role", json!(role))]);
                    ExitCode::SUCCESS
                }
                Err(e) => fail(&format!("seed failed: {e}")),
            }
        }
        Some("prune") if args.len() == 1 => {
            let cfg = match CollectorConfig::from_config(&config, &read_file) {
                Ok(c) => c,
                Err(e) => return fail(&e),
            };
            let store = Store::new(melt_pg::Pool::new(cfg.db, 1));
            match store.prune_before(cutoff(cfg.retention)) {
                Ok(w) => {
                    line(
                        "pruned",
                        &[("spans", json!(w.spans)), ("logs", json!(w.logs))],
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => fail(&format!("prune failed: {e}")),
            }
        }
        Some("rebuild-rollups") if args.len() == 1 => {
            let cfg = match CollectorConfig::from_config(&config, &read_file) {
                Ok(c) => c,
                Err(e) => return fail(&e),
            };
            let store = Store::new(melt_pg::Pool::new(cfg.db, 1));
            match store.rebuild_rollups() {
                Ok(r) => {
                    line(
                        "rollups_rebuilt",
                        &[("spans", json!(r.spans)), ("logs", json!(r.logs))],
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => fail(&format!("rebuild failed: {e}")),
            }
        }
        Some("serve") if args.len() == 1 => {
            let cfg = match CollectorConfig::from_config(&config, &read_file) {
                Ok(c) => c,
                Err(e) => return fail(&e),
            };
            let (tenants, retention, interval) = (
                cfg.receiver.credentials.len(),
                cfg.retention.as_secs(),
                cfg.prune_interval.as_secs(),
            );
            let collector = match Collector::start(cfg, |result| match result {
                Ok(w) => line(
                    "pruned",
                    &[("spans", json!(w.spans)), ("logs", json!(w.logs))],
                ),
                Err(e) => line("prune_failed", &[("message", json!(e.to_string()))]),
            }) {
                Ok(c) => c,
                Err(e) => return fail(&e),
            };
            line(
                "listening",
                &[
                    ("addr", json!(collector.addr().to_string())),
                    ("credentials", json!(tenants)),
                    ("retention_seconds", json!(retention)),
                    ("prune_interval_seconds", json!(interval)),
                ],
            );
            // The receiver is stateless: a stop signal ends the process and clients retry what was in flight.
            loop {
                std::thread::park();
            }
        }
        _ => fail(&format!(
            "usage: melt-collector seed | serve | prune | rebuild-rollups (credentials from MELT_COLLECTOR_CREDENTIALS or {CREDENTIALS_FILE_KEY})"
        )),
    }
}
