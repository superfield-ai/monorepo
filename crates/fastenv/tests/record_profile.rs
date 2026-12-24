//! The shipped `fastenv record-profile` (feature `fastenv-serve-pulls-layout-from-node-registry`).
//!
//! Canonical docs: "Recording the native-service run" in `crates/fastenv/docs/service-seam.md`.
//!
//! Everywhere, the CI lane included: a launcher that cannot be used is refused by name, with a
//! non-zero exit and no run written. At grant tier (`grant_host_*`, `FASTENV_HOST_GRANT=1`, named in
//! `ci/not-run-in-ci.tsv`): a copy of the binary outside the checkout records a run that passes the
//! gate `fastenv serve` applies. Advisory developer-host evidence, never protected-runner proof.
//!
//! Under io load (feature `fastenv-record-profile-disk-check-under-load`, "The limits case on a busy
//! disk" in `service-seam.md`). With `FASTENV_IO_LOAD=1` as well, `scripts/io-pressure-load.sh` holds
//! the host's io pressure at a median of 50 percent `full` or more while `record-profile` runs, five
//! times (`FASTENV_IO_LOAD_RUNS`). In each run the limits case and the inventory case each pass, or
//! their failure names the io pressure. Every run is made and printed before any is judged. It writes about 16 GiB at a time under
//! `$HOME/tmp` and removes it.

#[path = "support/fastenv_bin.rs"]
mod fastenv_bin;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use fastenv::conformance::native::NativeRun;
use fastenv::conformance::Outcome;
use fastenv::grant::GRANT_PATH;

/// A short private directory under `$HOME/tmp`, outside the checkout.
fn home_dir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix(&format!("rpt-{tag}-"))
        .tempdir_in(&base)
        .unwrap()
}

fn record(binary: &Path, dir: &Path, extra: &[&str]) -> Output {
    Command::new(binary)
        .arg("record-profile")
        .arg("--out")
        .arg(dir.join("evidence"))
        .arg("--work")
        .arg(dir.join("w"))
        .args(extra)
        .current_dir(dir)
        .env_clear()
        .env("HOME", std::env::var_os("HOME").expect("HOME"))
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("run fastenv record-profile")
}

#[test]
fn record_profile_refuses_an_unusable_launcher_by_name() {
    let dir = home_dir("refuse");
    let absent = dir.path().join("no-such-fastenv-ns");
    for (launcher, name) in [
        (absent.as_path(), "launcher-unreadable"),
        (Path::new("/bin/true"), "launcher-lacks-features"),
    ] {
        let o = record(
            Path::new(fastenv_bin::path()),
            dir.path(),
            &["--launcher", launcher.to_str().unwrap()],
        );
        let err = String::from_utf8_lossy(&o.stderr);
        println!("{}: {err}", o.status);
        assert_eq!(o.status.code(), Some(1), "{err}");
        assert!(err.contains(name), "{name}: {err}");
        assert!(o.stdout.is_empty(), "no run path is printed: {o:?}");
        assert!(!dir.path().join("evidence").exists(), "no run is written");
    }
}

fn grant_host_prerequisites() -> Result<(), String> {
    fastenv::grant::probe().map_err(|e| format!("fastenv-ns grant launcher unusable: {e}"))?;
    // record-profile exercises native jobs through the throwaway server; a delegated
    // cgroup subtree is required for the server to run jobs on a grant host.
    let dir = home_dir("probe-cgroup");
    let launched = fastenv::throwaway::ThrowawayServer::start(&fastenv::throwaway::Options {
        launcher: fastenv::throwaway::Launcher::Named(std::path::PathBuf::from(
            fastenv::grant::GRANT_PATH,
        )),
        parent: dir.path().join("srv"),
        integrations: fastenv::throwaway::Integrations::default(),
    })
    .map_err(|e| format!("throwaway server cannot start on grant host: {e}"))?;
    drop(launched);
    Ok(())
}

#[test]
fn grant_host_record_profile_from_a_copy_outside_the_checkout_records_a_run_serve_accepts() {
    // Build the program before anything here starts a clock or a short-lived process.
    fastenv_bin::path();
    let name =
        "grant_host_record_profile_from_a_copy_outside_the_checkout_records_a_run_serve_accepts";
    if std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1") {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            &format!(
                "{name}: needs the installed fastenv-ns with its AppArmor userns grant, \
             set FASTENV_HOST_GRANT=1 on a grant host"
            ),
        );
        return;
    }
    if let Err(reason) = grant_host_prerequisites() {
        panic!("{name}: missing grant-host prerequisite: {reason}");
    }
    let dir = home_dir("copy");
    let checkout = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .ancestors()
        .nth(2)
        .unwrap();
    assert!(
        !dir.path().starts_with(checkout),
        "{}",
        dir.path().display()
    );
    let copy = dir.path().join("fastenv");
    std::fs::copy(fastenv_bin::path(), &copy).unwrap();
    let o = record(&copy, dir.path(), &[]);
    let (out, err) = (
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr),
    );
    // The case summary and the printed path, without the server's own log lines.
    for line in err.lines().filter(|l| !l.starts_with('{')) {
        println!("{line}");
    }
    println!("{}: {out}", o.status);
    assert!(o.status.success(), "record-profile: {err}");
    assert_eq!(out.lines().count(), 1, "stdout is the path alone: {out}");
    let printed = PathBuf::from(out.trim());
    assert!(printed.starts_with(dir.path()), "{}", printed.display());
    // The check `fastenv serve` makes of the file its operator names.
    let proven =
        fastenv::wire_serve::proven_profile_evidence(&printed, Path::new(GRANT_PATH)).unwrap();
    assert_eq!(proven, "native-service");
}

const LIMITS: &str = "limits-oom-cpu-pids-and-observed-disk";
const INVENTORIES: &str = "recovery-process-mount-pin-and-credential-inventories";
/// The cases the load run judges.
const JUDGED: [&str; 2] = [LIMITS, INVENTORIES];

/// The `full` io pressure the load must reach, in percent.
const LOADED: f64 = 50.0;

/// The host's `full` io pressure over the last ten seconds, in percent.
fn io_full_avg10() -> f64 {
    let text = std::fs::read_to_string("/proc/pressure/io").expect("/proc/pressure/io");
    text.lines()
        .find_map(|l| l.strip_prefix("full "))
        .and_then(|l| l.split_whitespace().find_map(|f| f.strip_prefix("avg10=")))
        .and_then(|v| v.parse().ok())
        .expect("a full avg10 in /proc/pressure/io")
}

/// The load generator, stopped when dropped.
struct Load(Child);

impl Load {
    fn start(dir: &Path) -> Load {
        let script = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .join("scripts/io-pressure-load.sh");
        Load(
            Command::new("bash")
                .arg(script)
                .arg("3600")
                .arg(dir)
                .spawn()
                .expect("start io-pressure-load.sh"),
        )
    }

    fn running(&mut self) -> bool {
        self.0.try_wait().expect("the load generator").is_none()
    }
}

impl Drop for Load {
    fn drop(&mut self) {
        // SIGTERM, so the script stops fio and removes its files.
        let _ = Command::new("kill").arg(self.0.id().to_string()).status();
        let _ = self.0.wait();
    }
}

/// The recorded run's case `id`, and whether it meets the criterion: a pass, or a failure that names
/// the io pressure.
fn judged(run: &NativeRun, id: &str) -> (String, bool) {
    match &run.report.result(id).expect("a judged case").outcome {
        o @ Outcome::Asserted { .. } => (format!("{o:?}"), true),
        o @ Outcome::Failed { reason } => (
            format!("{o:?}"),
            reason.contains("host io pressure at the failure"),
        ),
        o => (format!("{o:?}"), false),
    }
}

#[test]
fn grant_host_record_profile_under_io_load_passes_the_limits_and_inventory_cases_or_names_the_io_pressure(
) {
    // Build the program before anything here starts a clock or a short-lived process.
    fastenv_bin::path();
    let name =
        "grant_host_record_profile_under_io_load_passes_the_limits_and_inventory_cases_or_names_the_io_pressure";
    let set = |k: &str| std::env::var(k).as_deref() == Ok("1");
    if !set("FASTENV_HOST_GRANT") || !set("FASTENV_IO_LOAD") {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            &format!(
                "{name}: loads the host's disk and needs the installed fastenv-ns with its \
             AppArmor userns grant, set FASTENV_HOST_GRANT=1 and FASTENV_IO_LOAD=1 on a grant host"
            ),
        );
        return;
    }
    if let Err(reason) = grant_host_prerequisites() {
        panic!("{name}: missing grant-host prerequisite: {reason}");
    }
    let runs: u32 = std::env::var("FASTENV_IO_LOAD_RUNS")
        .map(|v| v.parse().expect("FASTENV_IO_LOAD_RUNS"))
        .unwrap_or(5);
    assert!(runs > 0);
    let mut unmet = Vec::new();
    for run in 1..=runs {
        let dir = home_dir("load");
        let mut load = Load::start(&dir.path().join("io-load"));
        let began = Instant::now();
        while io_full_avg10() < LOADED {
            assert!(load.running(), "the load generator ended");
            assert!(
                began.elapsed() < Duration::from_secs(600),
                "run {run}: the load did not raise the full io pressure to {LOADED}%: {}",
                io_full_avg10()
            );
            std::thread::sleep(Duration::from_secs(1));
        }
        let done = AtomicBool::new(false);
        let (o, mut seen) = std::thread::scope(|s| {
            let sampler = s.spawn(|| {
                let mut seen = Vec::new();
                while !done.load(Ordering::SeqCst) {
                    seen.push(io_full_avg10());
                    std::thread::sleep(Duration::from_secs(1));
                }
                seen
            });
            let o = record(Path::new(fastenv_bin::path()), dir.path(), &[]);
            done.store(true, Ordering::SeqCst);
            (o, sampler.join().unwrap())
        });
        assert!(load.running(), "run {run}: the load ended before the run");
        seen.sort_by(f64::total_cmp);
        let (low, median, high) = (seen[0], seen[seen.len() / 2], seen[seen.len() - 1]);
        let evidence = std::fs::read_dir(dir.path().join("evidence"))
            .ok()
            .and_then(|mut d| d.next())
            .map(|e| e.unwrap().path());
        let Some(evidence) = evidence else {
            panic!(
                "run {run}: no run was written: {}",
                String::from_utf8_lossy(&o.stderr)
            );
        };
        let recorded: NativeRun =
            serde_json::from_slice(&std::fs::read(evidence).expect("the recorded run")).unwrap();
        // The other cases are not judged here. One that failed under the load is named.
        for c in &recorded.report.results {
            if let Outcome::Failed { reason } = &c.outcome {
                if !JUDGED.contains(&c.id.as_str()) {
                    println!("run {run}: another case failed, {}: {reason}", c.id);
                }
            }
        }
        println!(
            "run {run} of {runs}: {} s, full io pressure avg10 min {low} median {median} max {high}, \
             record-profile {}",
            began.elapsed().as_secs(),
            o.status
        );
        for id in JUDGED {
            let (outcome, met) = judged(&recorded, id);
            println!("run {run} of {runs}: {id}: {outcome}");
            if !met {
                unmet.push(format!("run {run}: {id}: {outcome}"));
            }
        }
        if median < LOADED {
            unmet.push(format!(
                "run {run}: the median full io pressure was {median}%, under {LOADED}%"
            ));
        }
    }
    assert!(unmet.is_empty(), "{}", unmet.join("\n"));
}
