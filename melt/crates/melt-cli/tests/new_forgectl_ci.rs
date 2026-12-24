//! `melt new <name> --ci forgectl` run as the real `melt` binary: the app gets `.forgectl.yaml` and an executable
//! `scripts/ci-gates.sh` and no `.github` path, `melt doctor` passes it, `--ci bogus` is refused before anything is
//! written, and the gate script runs every cargo check and fails when one fails.
//! `git`, `cargo` and `docker` are stub scripts on `PATH`, so nothing here needs the network or a real toolchain run.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn scratch(tag: &str) -> PathBuf {
    let d = Path::new(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join(format!("melt-new-forgectl-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

/// One libtest summary line, as `cargo test` prints it per test binary.
fn result_line(passed: u32, ignored: u32) -> String {
    format!(
        "test result: ok. {passed} passed; 0 failed; {ignored} ignored; 0 measured; 0 filtered out; finished in 0.01s\n"
    )
}

/// A bin directory of stubs. `cargo` appends its arguments to `$STUB_LOG` and exits 1 when they contain `$STUB_FAIL`.
/// `cargo test --lib` prints `$STUB_LIB` and `cargo test --test '*'` prints `$STUB_INT`; unset, each prints one passing
/// libtest line. `cargo metadata` names one integration test target, or none when `$STUB_NO_INT` is set.
fn stubs(dir: &Path) -> PathBuf {
    let bin = dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let pass = result_line(1, 0);
    let pass = pass.trim_end();
    let cargo = format!(
        "#!/bin/sh\n[ -n \"$STUB_LOG\" ] && echo \"$*\" >> \"$STUB_LOG\"\ncase \"$*\" in *\"${{STUB_FAIL:-<none>}}\"*) exit 1;; esac\ncase \"$*\" in\n  metadata*) [ -z \"$STUB_NO_INT\" ] && printf '%s' '{{\"packages\":[{{\"targets\":[{{\"kind\":[\"test\"]}}]}}]}}' || printf '%s' '{{\"packages\":[]}}';;\n  test*--lib*) printf '%s' \"${{STUB_LIB-{pass}\n}}\";;\n  test*\"--test \"*) printf '%s' \"${{STUB_INT-{pass}\n}}\";;\nesac\nexit 0\n"
    );
    let cargo = cargo.as_str();
    for (tool, body) in [
        ("cargo", cargo),
        ("git", "#!/bin/sh\nexit 0\n"),
        ("docker", "#!/bin/sh\nexit 0\n"),
    ] {
        let p = bin.join(tool);
        fs::write(&p, body).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

/// The stubs first, then the system directories for `bash`, `sh` and `dirname`.
fn path_with(bin: &Path) -> String {
    format!("{}:/usr/local/bin:/usr/bin:/bin", bin.display())
}

fn melt(dir: &Path, bin: &Path, args: &[&str]) -> Output {
    Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .current_dir(dir)
        .env("PATH", path_with(bin))
        .args(args)
        .output()
        .unwrap()
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn melt_new_ci_forgectl_writes_the_gate_and_passes_doctor() {
    let dir = scratch("new");
    let bin = stubs(&dir);
    let out = melt(&dir, &bin, &["new", "demo", "--ci", "forgectl"]);
    assert!(out.status.success(), "melt new failed: {}", text(&out));
    let app = dir.join("demo");
    assert!(app.join(".forgectl.yaml").is_file());
    assert!(app.join("scripts/ci-gates.sh").is_file());
    assert!(
        !app.join(".github").exists(),
        "a forgectl-mode app has a .github path"
    );
    let mode = fs::metadata(app.join("scripts/ci-gates.sh"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o111, 0o111, "ci-gates.sh is not executable");

    let doctor = melt(&dir, &bin, &["doctor", "demo"]);
    assert_eq!(doctor.status.code(), Some(0), "doctor: {}", text(&doctor));
    assert!(
        String::from_utf8_lossy(&doctor.stdout).contains("doctor: no errors"),
        "{}",
        text(&doctor)
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn melt_new_ci_bogus_exits_2_and_writes_nothing() {
    let dir = scratch("bogus");
    let bin = stubs(&dir);
    let out = melt(&dir, &bin, &["new", "demo", "--ci", "bogus"]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(!dir.join("demo").exists(), "--ci bogus created a directory");
    let _ = fs::remove_dir_all(&dir);
}

/// Runs the generated gate script with the cargo stub logging to `log` and failing on `fail` (if given).
fn run_gate(app: &Path, bin: &Path, log: &Path, fail: Option<&str>) -> Output {
    let mut cmd = Command::new("bash");
    cmd.current_dir(app)
        .env("PATH", path_with(bin))
        .env("STUB_LOG", log)
        .env_remove("STUB_LIB")
        .env_remove("STUB_INT")
        .env_remove("STUB_NO_INT")
        .env_remove("FORGECTL_CI_REPORT")
        .arg("scripts/ci-gates.sh");
    match fail {
        Some(f) => cmd.env("STUB_FAIL", f),
        None => cmd.env_remove("STUB_FAIL"),
    };
    cmd.output().unwrap()
}

#[test]
fn the_generated_gate_script_runs_every_check_and_fails_on_a_failure() {
    let dir = scratch("gate");
    let bin = stubs(&dir);
    let out = melt(&dir, &bin, &["new", "demo", "--ci", "forgectl"]);
    assert!(out.status.success(), "melt new failed: {}", text(&out));
    let app = dir.join("demo");

    let syntax = Command::new("bash")
        .args(["-n", "scripts/ci-gates.sh"])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(syntax.status.success(), "bash -n: {}", text(&syntax));

    let log = dir.join("cargo.log");
    let ok = run_gate(&app, &bin, &log, None);
    assert!(
        ok.status.success(),
        "gate failed with passing stubs: {}",
        text(&ok)
    );
    let calls = fs::read_to_string(&log).unwrap();
    for want in [
        "build --workspace --locked",
        "clippy --workspace --all-targets --locked",
        "fmt --all -- --check",
        "test --workspace --lib --bins --locked",
        "test --workspace --test * --locked",
    ] {
        assert!(
            calls.lines().any(|l| l.starts_with(want)),
            "cargo {want} was not run: {calls}"
        );
    }

    assert!(
        !calls.contains("--tests"),
        "the gate runs --tests, which reruns every unit test: {calls}"
    );

    for fail in ["build", "clippy", "fmt", "metadata", "--lib", "--test *"] {
        let _ = fs::remove_file(&log);
        let bad = run_gate(&app, &bin, &log, Some(fail));
        assert!(
            !bad.status.success(),
            "gate passed although cargo {fail} failed: {}",
            text(&bad)
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

/// Runs the generated gate with the test steps printing `lib` and `int`, and the report path set.
fn run_gate_reporting(app: &Path, bin: &Path, report: &Path, lib: &str, int: &str) -> Output {
    Command::new("bash")
        .current_dir(app)
        .env("PATH", path_with(bin))
        .env_remove("STUB_LOG")
        .env_remove("STUB_FAIL")
        .env_remove("STUB_NO_INT")
        .env("STUB_LIB", lib)
        .env("STUB_INT", int)
        .env("FORGECTL_CI_REPORT", report)
        .arg("scripts/ci-gates.sh")
        .output()
        .unwrap()
}

/// `ci-shell-gate-writes-no-test-report-reads-as-executed-zero`: the generated gate sums every libtest `test result:`
/// line of its test steps into the report forgectl reads, and fails when those steps executed no test.
#[test]
fn the_generated_gate_writes_the_summed_test_report_and_refuses_a_hollow_run() {
    let dir = scratch("report");
    let bin = stubs(&dir);
    let out = melt(&dir, &bin, &["new", "demo", "--ci", "forgectl"]);
    assert!(out.status.success(), "melt new failed: {}", text(&out));
    let app = dir.join("demo");
    let report = dir.join("report.json");

    // 5 passed 1 ignored, 3 passed, 0 passed: collected 9, executed 8.
    let lib = format!(
        "running 6 tests\n{}{}",
        result_line(5, 1),
        result_line(0, 0)
    );
    let int = result_line(3, 0);
    let ok = run_gate_reporting(&app, &bin, &report, &lib, &int);
    assert!(ok.status.success(), "gate failed: {}", text(&ok));
    let written: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&report).expect("the gate wrote no report"))
            .unwrap();
    assert_eq!(written["collected"], 9, "{written}");
    assert_eq!(written["executed"], 8, "{written}");

    // Only `0 passed` lines: no test executed, so the gate fails, and still says so in the report.
    let _ = fs::remove_file(&report);
    let empty = result_line(0, 0);
    let hollow = run_gate_reporting(&app, &bin, &report, &empty, &empty);
    assert!(
        !hollow.status.success(),
        "a gate whose test steps executed no test passed: {}",
        text(&hollow)
    );
    assert!(
        text(&hollow).contains("executed no test"),
        "{}",
        text(&hollow)
    );
    let written: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&report).expect("the hollow run wrote no report"))
            .unwrap();
    assert_eq!(written["executed"], 0, "{written}");
    let _ = fs::remove_dir_all(&dir);
}
