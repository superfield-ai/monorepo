// efficiency-bench — launch, prepare-to-ready and queue-to-first-useful-work baselines.
//
// Canonical docs: docs/technical/runtime-architecture/11-testing.md ("Benchmarks") and
// crates/fastenv/docs/service-seam.md ("Efficiency benchmark, as implemented").
//
// Usage: efficiency-bench [--attempts N] [--runs R] [--tier host|grant|both] [--out DIR]
//                         [--idle-ms MS] [--defeat]
// Raw per-attempt records go to DIR/raw-<tier>.jsonl (keep out of git). The summary goes to stdout.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use fastenv::efficiency::*;

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let attempts: usize = arg(&args, "--attempts")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1000);
    let runs: u32 = arg(&args, "--runs")
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);
    let tier = arg(&args, "--tier").unwrap_or_else(|| "both".into());
    let idle_ms: u64 = arg(&args, "--idle-ms")
        .and_then(|v| v.parse().ok())
        .unwrap_or(3000);
    let out_dir = PathBuf::from(arg(&args, "--out").unwrap_or_else(|| "efficiency-out".into()));
    std::fs::create_dir_all(&out_dir).expect("create --out");
    let scratch = tempfile::tempdir().expect("scratch");
    let started = Instant::now();

    let mut launchers: Vec<Launcher> = Vec::new();
    let mut not_run: Vec<String> = Vec::new();
    if tier == "host" || tier == "both" {
        launchers.push(Launcher::host(scratch.path()));
    }
    if tier == "grant" || tier == "both" {
        match Launcher::grant(scratch.path()) {
            Ok(l) => launchers.push(l),
            Err(e) => not_run.push(format!("grant_host: not run: {e}")),
        }
    }

    let mut report = serde_json::Map::new();
    report.insert("commit".into(), env_or_git().into());
    report.insert(
        "kernel".into(),
        std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .unwrap_or_default()
            .trim()
            .into(),
    );
    report.insert("attempts_per_run".into(), attempts.into());
    report.insert("runs".into(), runs.into());
    report.insert(
        "evidence".into(),
        "advisory: developer host, not protected".into(),
    );
    report.insert(
        "energy".into(),
        serde_json::to_value(EnergyClaim::Unproven).unwrap(),
    );
    report.insert(
        "energy_note".into(),
        "unproven: no documented power method (no RAPL or meter workflow) exists for this host"
            .into(),
    );
    report.insert(
        "launch_slo".into(),
        serde_json::to_value(LAUNCH_SLO).unwrap(),
    );
    report.insert(
        "full_path_slo_proposed".into(),
        serde_json::to_value(FULL_PATH_SLO).unwrap(),
    );

    let mut tiers = Vec::new();
    for launcher in &launchers {
        let name = format!("{:?}", launcher.tier()).to_lowercase();
        let cfg = Config::new(attempts, runs);
        let tele = Telemetry::bounded(256, Duration::from_micros(20));
        let mut raw = Vec::new();
        let mut summaries = Vec::new();
        for m in [
            Measure::Launch,
            Measure::PrepareToReady,
            Measure::QueueToFirstUsefulWork,
        ] {
            summaries.extend(run_matrix(
                launcher,
                &cfg,
                &tele,
                scratch.path(),
                m,
                &mut raw,
            ));
        }
        let verdicts: Vec<_> = summaries
            .iter()
            .map(|s| {
                let slo = if s.measure == Measure::Launch {
                    &LAUNCH_SLO
                } else {
                    &FULL_PATH_SLO
                };
                serde_json::json!({
                    "measure": s.measure, "condition": s.condition, "verdict": evaluate(slo, s)
                })
            })
            .collect();
        let idle = idle_overhead(launcher, Duration::from_millis(idle_ms)).ok();
        // Raw records, one JSON object per line.
        let mut raw_text = String::new();
        for r in &raw {
            raw_text.push_str(&serde_json::to_string(r).unwrap());
            raw_text.push('\n');
        }
        let raw_path = out_dir.join(format!("raw-{name}.jsonl"));
        std::fs::write(&raw_path, &raw_text).expect("write raw");
        tiers.push(serde_json::json!({
            "tier": launcher.tier(),
            "summaries": summaries,
            "slo_verdicts": verdicts,
            "idle": idle,
            "raw_file": raw_path.display().to_string(),
            "raw_bytes": raw_text.len(),
            "tele_samples_received": *tele.received.lock().unwrap(),
        }));
    }
    report.insert("tiers".into(), tiers.into());
    report.insert(
        "storage".into(),
        serde_json::to_value(storage_overhead(scratch.path(), 10).expect("storage")).unwrap(),
    );

    if args.iter().any(|a| a == "--defeat") {
        let l = &launchers[0];
        let (launch, full, ls, fs) = defeat_run(l, scratch.path(), 24);
        report.insert(
            "defeat_run".into(),
            serde_json::json!({
                "launch_only": launch, "full_path": full,
                "launch_attempts": ls.attempts, "full_path_attempts": fs.attempts,
                "full_path_failed": fs.failed, "telemetry_dropped": fs.telemetry_dropped,
            }),
        );
    }

    not_run.push("cold image or unpack: no OCI image is unpacked here (page cache is not dropped without root)".into());
    not_run.push("cold program is a fresh copy of the binary, not an evicted page cache".into());
    not_run.push("credential activation is a fixture stage, not CCSD activation".into());
    not_run.push("queue is an in-process queue, not the Melt scheduler queue".into());
    not_run.push("disk pressure: concurrent condition adds CPU and process pressure only".into());
    not_run.push("energy: no documented power method".into());
    report.insert("not_measured".into(), not_run.into());
    report.insert(
        "wall_seconds".into(),
        started.elapsed().as_secs_f64().into(),
    );

    println!("{}", serde_json::to_string_pretty(&report).unwrap());
}

fn env_or_git() -> String {
    if let Ok(v) = std::env::var("GIT_COMMIT") {
        return v;
    }
    std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}
