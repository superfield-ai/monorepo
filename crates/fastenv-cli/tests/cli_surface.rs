// cli_surface.rs — the command-line surface of the default programs.
//
// fixtures/cli_surface.json holds the output and exit code of each invocation, recorded from the
// `fastenv` and `fastenv-throwaway` programs built from package fastenv at commit b5b9d2349, before
// the programs moved to this package. Every case must print the same bytes and exit the same way.
// Canonical docs: melt/docs/decisions.md, 2026-12-22.

use std::process::{Command, Stdio};

#[derive(serde::Deserialize)]
struct Case {
    case: String,
    program: String,
    args: Vec<String>,
    code: i32,
    stdout: String,
    stderr: String,
}

/// The usage errors and top-level cases the fixtures must hold, so a dropped case fails.
const REQUIRED: &[&str] = &[
    "help-long",
    "help-short",
    "version",
    "no-verb",
    "unknown-verb",
    "missing-required-watchdog",
    "requires-wire-socket-needs-wire-config",
    "requires-out-ccsd-needs-ccsd-socket",
    "group-destination-missing",
    "group-destination-both",
    "conflicts-ccsd-socket-with-out",
    "throwaway-help",
    "throwaway-missing-argument",
];

fn cases() -> Vec<Case> {
    serde_json::from_str(include_str!("fixtures/cli_surface.json")).expect("the fixtures parse")
}

#[test]
fn the_programs_print_the_recorded_bytes_and_exit_codes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut wrong = Vec::new();
    for c in cases() {
        let program = match c.program.as_str() {
            "fastenv" => &*std::env::var("CARGO_BIN_EXE_fastenv").unwrap().leak(),
            "fastenv-throwaway" => &*std::env::var("CARGO_BIN_EXE_fastenv-throwaway")
                .unwrap()
                .leak(),
            other => panic!("unknown program {other}"),
        };
        let out = Command::new(program)
            .args(&c.args)
            .env_clear()
            .current_dir(dir.path())
            .stdin(Stdio::null())
            .output()
            .expect("run the program");
        if out.status.code() != Some(c.code)
            || out.stdout != c.stdout.as_bytes()
            || out.stderr != c.stderr.as_bytes()
        {
            wrong.push(format!(
                "{}: {} {:?}\n  recorded exit {}, stdout {:?}, stderr {:?}\n  got exit {:?}, stdout {:?}, stderr {:?}",
                c.case,
                c.program,
                c.args,
                c.code,
                c.stdout,
                c.stderr,
                out.status.code(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn every_verb_and_required_case_is_recorded() {
    let cases = cases();
    let has = |name: &str| cases.iter().any(|c| c.case == name);
    for name in REQUIRED {
        assert!(has(name), "no recorded case {name}");
    }
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_fastenv").unwrap().leak())
        .arg("--help")
        .env_clear()
        .output()
        .expect("fastenv --help");
    let help = String::from_utf8(out.stdout).expect("UTF-8 help");
    let verbs: Vec<&str> = help
        .lines()
        .skip_while(|l| *l != "Commands:")
        .skip(1)
        .take_while(|l| !l.is_empty())
        .filter_map(|l| l.split_whitespace().next())
        .filter(|v| *v != "help")
        .collect();
    assert!(verbs.len() > 10, "no verbs read from:\n{help}");
    for verb in verbs {
        assert!(
            has(&format!("help-of-{verb}")),
            "no recorded --help of the verb {verb}"
        );
    }
}
