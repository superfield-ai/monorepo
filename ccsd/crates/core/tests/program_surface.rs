//! The outer surface of the nine shipped programs, recorded from the binaries
//! built before their code moved into `ccsd_core::programs` (feature
//! `ccsd-core-programs-are-library-entry-points`). Every check starts the real
//! binaries. A recording is `data/program_surface/<binary>.<case>`: the exit
//! status, then the standard output and the standard error bytes, each after
//! its length.
//! The two `ccsd` recordings were made again when its usage text gained the
//! leading argument flags (`ccsd-core-starts-child-roles-from-a-command`), and
//! the three `ccsd-ctl` recordings when `artifacts sbom` gained `--name` and
//! `--version` (`ccsd-release-artifacts-cover-the-melt-program`) and again when
//! `install` gained its program flags and `check-program`
//! (`ccsd-hardened-install-check-covers-the-melt-program`), and again when
//! `install plan` gained its socket flags and `--audit-shipper-arg`
//! (`ccsd-install-plan-prints-every-service-step`).
//!
//! `data/program_surface/unit_tests.txt` is the unit test list
//! `cargo test -p ccsd-core --bins -- --list` printed before the move, one
//! `<binary> <test name>` per line.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

static BINS: std::sync::LazyLock<&[(&str, &str)]> = std::sync::LazyLock::new(|| {
    Vec::leak(vec![
        (
            "ccsd",
            (&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak()),
        ),
        (
            "ccsd-pg-broker",
            (&*std::env::var("CARGO_BIN_EXE_ccsd-pg-broker")
                .unwrap()
                .leak()),
        ),
        (
            "ccsd-monitor",
            (&*std::env::var("CARGO_BIN_EXE_ccsd-monitor").unwrap().leak()),
        ),
        (
            "ccsd-proxy",
            (&*std::env::var("CARGO_BIN_EXE_ccsd-proxy").unwrap().leak()),
        ),
        (
            "ccsd-provider-broker",
            (&*std::env::var("CARGO_BIN_EXE_ccsd-provider-broker")
                .unwrap()
                .leak()),
        ),
        (
            "ccsd-mcp",
            (&*std::env::var("CARGO_BIN_EXE_ccsd-mcp").unwrap().leak()),
        ),
        (
            "ccsd-seal-service",
            (&*std::env::var("CARGO_BIN_EXE_ccsd-seal-service")
                .unwrap()
                .leak()),
        ),
        (
            "ccsd-ctl",
            (&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak()),
        ),
        (
            "ccsd-approver",
            (&*std::env::var("CARGO_BIN_EXE_ccsd-approver").unwrap().leak()),
        ),
    ])
});

fn data(name: &str) -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("tests/data/program_surface")
        .join(name)
}

fn run(exe: &str, args: &[&OsStr]) -> Output {
    Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .current_dir(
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
        .output()
        .expect("start the binary")
}

fn render(out: &Output) -> String {
    let status = out
        .status
        .code()
        .map_or_else(|| "signal".to_string(), |c| c.to_string());
    let text = |b: &[u8]| String::from_utf8(b.to_vec()).expect("UTF-8 output");
    format!(
        "status {status}\nstdout {}\n{}stderr {}\n{}",
        out.stdout.len(),
        text(&out.stdout),
        out.stderr.len(),
        text(&out.stderr)
    )
}

fn assert_recorded(name: &str, case: &str, out: &Output) {
    let file = format!("{name}.{case}");
    let want = std::fs::read_to_string(data(&file)).expect("a recording");
    assert_eq!(
        render(out),
        want,
        "{name} differs from the recording {file}"
    );
}

#[test]
fn each_binary_answers_as_it_did_before_the_move() {
    let cases: [(&str, &[&str]); 2] = [
        ("no-arguments", &[]),
        ("unknown-argument", &["--no-such-argument"]),
    ];
    for (name, exe) in *BINS {
        for (case, args) in cases {
            let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
            assert_recorded(name, case, &run(exe, &args));
        }
    }
}

#[test]
fn ccsd_ctl_refuses_an_argument_that_is_not_utf8_without_showing_it() {
    let out = run(
        &*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak(),
        &[OsStr::from_bytes(b"\xff")],
    );
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.starts_with("ccsd-ctl: argument 1 is not UTF-8 (not shown)\n"),
        "{err}"
    );
    assert_recorded("ccsd-ctl", "not-utf8", &out);
}

/// The other programs panicked in `std::env::args` before the move, printing
/// the bytes. They still end with status 101 and name only the position.
#[test]
fn the_other_programs_do_not_show_an_argument_that_is_not_utf8() {
    for (name, exe) in BINS.iter().filter(|(n, _)| *n != "ccsd-ctl") {
        let out = run(exe, &[OsStr::from_bytes(b"shown-if-leaked\xff")]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(101), "{name}: {err}");
        assert!(
            err.contains("argument 1 is not UTF-8 (not shown)"),
            "{name}: {err}"
        );
        assert!(!err.contains("shown-if-leaked"), "{name}: {err}");
    }
}

/// The unit tests `cargo test -p ccsd-core --lib -- --list` prints.
fn library_unit_tests() -> BTreeSet<String> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    // `<target>/<profile>/deps/program_surface-<hash>`.
    let exe = std::env::current_exe().expect("this test binary");
    let mut cmd = Command::new(cargo);
    cmd.args(["test", "--offline", "-q", "-p", "ccsd-core", "--lib"]);
    if exe
        .ancestors()
        .nth(2)
        .is_some_and(|p| p.ends_with("release"))
    {
        cmd.arg("--release");
    }
    cmd.args(["--", "--list"])
        .env(
            "CARGO_TARGET_DIR",
            exe.ancestors().nth(3).expect("a target directory"),
        )
        .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak());
    let out = cmd.output().expect("run cargo");
    assert!(
        out.status.success(),
        "cargo test --lib -- --list: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.strip_suffix(": test"))
        .map(str::to_string)
        .collect()
}

#[test]
fn every_unit_test_of_the_binaries_is_now_a_library_unit_test() {
    let recorded = std::fs::read_to_string(data("unit_tests.txt")).expect("the recorded list");
    assert!(recorded.lines().count() > 20, "the recorded list is short");
    let have = library_unit_tests();
    let missing: Vec<String> = recorded
        .lines()
        .map(|l| {
            let (bin, test) = l.split_once(' ').expect("`binary test`");
            format!("programs::{}::{test}", bin.replace('-', "_"))
        })
        .filter(|n| !have.contains(n))
        .collect();
    assert!(missing.is_empty(), "not listed by --lib: {missing:#?}");
}
