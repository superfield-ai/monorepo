//! The surface of the four programs of `ccsd-audit`: the bytes and exit
//! statuses recorded from the binaries built before each program moved into the
//! library (`tests/data/program_surface/`), the one-line `main` of each binary,
//! and no `std::process::exit` in the program modules.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

static SHIPPER: std::sync::LazyLock<(&str, &str)> = std::sync::LazyLock::new(|| {
    (
        "ccsd-audit-shipper",
        (&*std::env::var("CARGO_BIN_EXE_ccsd-audit-shipper")
            .unwrap()
            .leak()),
    )
});
static SINK: std::sync::LazyLock<(&str, &str)> = std::sync::LazyLock::new(|| {
    (
        "ccsd-audit-sink",
        (&*std::env::var("CARGO_BIN_EXE_ccsd-audit-sink")
            .unwrap()
            .leak()),
    )
});
static VERIFIER: std::sync::LazyLock<(&str, &str)> = std::sync::LazyLock::new(|| {
    (
        "ccsd-audit-verifier",
        (&*std::env::var("CARGO_BIN_EXE_ccsd-audit-verifier")
            .unwrap()
            .leak()),
    )
});
static STORE: std::sync::LazyLock<(&str, &str)> = std::sync::LazyLock::new(|| {
    (
        "ccsd-checkpoint-store",
        (&*std::env::var("CARGO_BIN_EXE_ccsd-checkpoint-store")
            .unwrap()
            .leak()),
    )
});

/// One run in an empty directory that holds a good seed file `seed`.
fn run<S: AsRef<OsStr>>(bin: (&str, &str), args: &[S]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let seed = dir.path().join("seed");
    std::fs::write(&seed, format!("{}\n", "7".repeat(64))).unwrap();
    std::fs::set_permissions(&seed, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut child = Command::new(bin.1)
        .args(args)
        .current_dir(dir.path())
        .env_remove("RUST_BACKTRACE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let end = Instant::now() + Duration::from_secs(60);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > end {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("{} did not end", bin.0);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

fn recorded(bin: (&str, &str), args: &[&str], case: &str) {
    let data = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("tests/data/program_surface");
    let read = |ext: &str| std::fs::read(data.join(format!("{case}.{ext}"))).unwrap();
    let out = run(bin, args);
    let name = bin.0;
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&read("stdout")),
        "{name} {args:?}: standard output"
    );
    assert_eq!(
        out.stdout,
        read("stdout"),
        "{name} {args:?}: standard output"
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&read("stderr")),
        "{name} {args:?}: standard error"
    );
    assert_eq!(
        out.stderr,
        read("stderr"),
        "{name} {args:?}: standard error"
    );
    let status: i32 = String::from_utf8(read("status"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(out.status.code(), Some(status), "{name} {args:?}: status");
}

#[test]
fn no_arguments_print_the_recorded_bytes() {
    recorded(*SHIPPER, &[], "shipper-no-args");
    recorded(*SINK, &[], "sink-no-args");
    recorded(*STORE, &[], "checkpoint-store-no-args");
}

#[test]
fn a_bad_number_prints_the_recorded_bytes() {
    recorded(
        *SHIPPER,
        &["--core-socket", "A", "--sink", "B", "--sink-uid", "x"],
        "shipper-bad-sink-uid",
    );
    recorded(
        *SINK,
        &["--dir", "D", "--socket", "S", "--socket-gid", "x"],
        "sink-bad-socket-gid",
    );
    recorded(
        *STORE,
        &[
            "--seed-file",
            "seed",
            "--sink",
            "B",
            "--head-dir",
            "H",
            "--socket",
            "S",
            "--core-uid",
            "x",
        ],
        "checkpoint-store-bad-core-uid",
    );
}

#[test]
fn the_checkpoint_store_prints_its_key_before_the_usage_line() {
    recorded(
        *STORE,
        &["--seed-file", "seed"],
        "checkpoint-store-seed-only",
    );
}

#[test]
fn the_verifier_with_no_arguments_panics_naming_the_seed_file() {
    let out = run::<&str>(*VERIFIER, &[]);
    assert_eq!(out.status.code(), Some(101));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.lines().any(|l| l == "missing --seed-file"), "{err}");
}

#[test]
fn an_argument_that_is_not_utf8_is_named_by_position_and_not_printed() {
    for bin in [*SHIPPER, *SINK, *VERIFIER, *STORE] {
        let out = run(bin, &[OsStr::from_bytes(b"zq\xffzq")]);
        assert_eq!(out.status.code(), Some(101), "{}", bin.0);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("argument 1 is not UTF-8"), "{}: {err}", bin.0);
        assert!(!err.contains("zq"), "{}: {err}", bin.0);
    }
}

/// The Rust files of `dir`, as name and text without comment lines.
fn sources(dir: &str) -> Vec<(String, String)> {
    let dir = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join(dir);
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "rs"))
        .map(|p| {
            let text: String = std::fs::read_to_string(&p)
                .unwrap()
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .collect();
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            (name, text.split_whitespace().collect())
        })
        .collect();
    files.sort();
    files
}

#[test]
fn each_binary_is_one_call_of_its_entry_function() {
    let files = sources("src/bin");
    assert_eq!(files.len(), 4, "{files:?}");
    for (name, text) in files {
        let entry = name.trim_end_matches(".rs").replace('-', "_");
        let want = format!(
            "usestd::process::ExitCode;fnmain()->ExitCode{{\
             ccsd_audit::programs::{entry}(std::env::args_os().skip(1).collect())}}"
        );
        assert_eq!(text, want, "src/bin/{name}");
    }
}

#[test]
fn no_program_module_ends_the_process() {
    let files = sources("src/programs");
    assert!(files.len() >= 5, "{files:?}");
    for (name, text) in files {
        // `exit(` also catches `use std::process::exit` followed by a call.
        assert!(
            !text.contains("process::exit") && !text.contains("exit("),
            "src/programs/{name} calls std::process::exit"
        );
    }
}
