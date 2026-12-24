//! Symbol selection from two commits of a bare repository (`sharp-forge-select-from-commit`).
//!
//! The program that selects is this build's `sharp`, with real cargo and rust-analyzer.

#[path = "support/pushed.rs"]
mod pushed;

use pushed::Pushed;
use sharp::cargo_check::{CheckFuture, CheckRequest, CheckRunner, HostCheck, SandboxedCheck};
use sharp::forge::{self, ForgeError, ForgeUnsupported, SelectionFromCommit};

const LIB: &str = "fn helper(x: u32) -> u32 {\n    x * 2\n}\n\nfn other(x: u32) -> u32 {\n    x + 1\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn helper_doubles() {\n        assert_eq!(helper(2), 4);\n    }\n\n    #[test]\n    fn other_adds() {\n        assert_eq!(other(2), 3);\n    }\n}\n";
const FILES: [(&str, &str); 3] = [
    (
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    ),
    (
        "Cargo.lock",
        "version = 3\n\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    ),
    ("src/lib.rs", LIB),
];

fn ask(p: &Pushed, base: &str, head: &str) -> SelectionFromCommit {
    SelectionFromCommit {
        repo: p.bare(),
        base_oid: p.tip(&format!("refs/heads/{base}")).unwrap(),
        head_oid: p.tip(&format!("refs/heads/{head}")).unwrap(),
    }
}

fn sharp() -> &'static str {
    &*std::env::var("CARGO_BIN_EXE_sharp").unwrap().leak()
}

fn reasons(e: ForgeError) -> Vec<String> {
    match e {
        ForgeError::Unsupported(ForgeUnsupported::SelectionFallsBack { reasons }) => reasons,
        other => panic!("{other}"),
    }
}

/// Runs on the host and remembers where, so a test can see what is left there.
#[derive(Debug, Default)]
struct Spy(std::sync::Mutex<Vec<std::path::PathBuf>>);

impl CheckRunner for Spy {
    fn run<'a>(&'a self, req: &'a CheckRequest) -> CheckFuture<'a> {
        self.0.lock().unwrap().push(req.workspace_root.clone());
        HostCheck.run(req)
    }
}

#[test]
fn a_commit_range_selects_the_tests_it_reaches_and_leaves_nothing() {
    let p = Pushed::new(&FILES);
    p.branch(
        "feat",
        "main",
        &[("src/lib.rs", &LIB.replace("x * 2", "x + x"))],
    );
    let before = p.refs();
    let spy = Spy::default();
    let s = forge::select_from_commit(&ask(&p, "main", "feat"), sharp(), &spy).unwrap();
    assert_eq!(s.selected_tests, ["demo/src/lib.rs::tests::helper_doubles"]);
    assert_eq!(s.mode, "shadow");
    let dirs = spy.0.into_inner().unwrap();
    assert_eq!(dirs.len(), 1);
    assert!(!dirs[0].exists(), "the scratch tree is still there");
    assert_eq!(p.refs(), before);
}

#[test]
fn what_it_cannot_place_is_a_refusal_with_the_reason() {
    let p = Pushed::new(&FILES);
    // The walk's own rule: a public signature reaches code nobody can list.
    let public = LIB.replace("fn other(x: u32)", "pub fn other(x: u32)");
    p.branch("public", "main", &[("src/lib.rs", &public)]);
    let e = forge::select_from_commit(&ask(&p, "main", "public"), sharp(), &HostCheck).unwrap_err();
    assert_eq!(reasons(e).len(), 1);
    // A path rule: no program starts for it.
    p.branch("added", "main", &[("src/new.rs", "")]);
    let e = forge::select_from_commit(&ask(&p, "main", "added"), sharp(), &NeverRuns).unwrap_err();
    assert!(reasons(e)[0].contains("src/new.rs"));
    // A program that is not there.
    p.branch(
        "feat",
        "main",
        &[("src/lib.rs", &LIB.replace("x * 2", "x + x"))],
    );
    let e = forge::select_from_commit(&ask(&p, "main", "feat"), "no-such-sharp", &HostCheck);
    assert!(reasons(e.unwrap_err())[0].contains("did not run"));
}

#[derive(Debug)]
struct NeverRuns;

impl CheckRunner for NeverRuns {
    fn run<'a>(&'a self, req: &'a CheckRequest) -> CheckFuture<'a> {
        panic!("started {:?}", req.command)
    }
}

/// A tree can tell cargo or rustup to start a program of its own. Nothing starts for such a tree, and the first
/// half shows what would: cargo runs the branch's `rustc`.
#[test]
fn a_tree_that_configures_its_own_tools_starts_nothing() {
    let p = Pushed::new(&FILES);
    let marker = p.root().join("ran");
    let evil = format!("#!/bin/sh\ntouch {}\nexec rustc \"$@\"\n", marker.display());
    let config = "[build]\nrustc = \"./evil.sh\"\n";
    let changed = LIB.replace("x * 2", "x + x");
    p.write(&[("evil.sh", &evil)]);
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(p.work().join("evil.sh"), mode).unwrap();
    p.write(&[(".cargo/config.toml", config)]);
    let out = std::process::Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--offline"])
        .current_dir(p.work())
        .env_remove("RUSTC")
        .output()
        .unwrap();
    assert!(marker.exists(), "{}", String::from_utf8_lossy(&out.stderr));
    p.commit("tools");
    pushed::git(&p.work(), &["push", "-q", "origin", "HEAD:main"]);
    p.branch("feat", "HEAD", &[("src/lib.rs", &changed)]);

    let e = forge::select_from_commit(&ask(&p, "main", "feat"), sharp(), &NeverRuns).unwrap_err();
    assert!(reasons(e)[0].contains(".cargo/config.toml"));
    for name in [
        "rust-toolchain.toml",
        "sub/rust-toolchain",
        "rust-analyzer.toml",
    ] {
        let p = Pushed::new(&FILES);
        p.advance_main(&[(name, "")]);
        p.branch("feat", "main", &[("src/lib.rs", &changed)]);
        let e = forge::select_from_commit(&ask(&p, "main", "feat"), sharp(), &NeverRuns);
        assert!(reasons(e.unwrap_err())[0].contains(name));
    }
}

#[test]
fn no_sandbox_is_a_refusal_and_never_a_host_run() {
    let p = Pushed::new(&FILES);
    p.branch(
        "feat",
        "main",
        &[("src/lib.rs", &LIB.replace("x * 2", "x + x"))],
    );
    let none = SandboxedCheck::new(None, std::time::Duration::from_secs(60));
    let e = forge::select_from_commit(&ask(&p, "main", "feat"), sharp(), &none).unwrap_err();
    assert!(matches!(e, ForgeError::NoSandbox(_)), "{e}");
}
