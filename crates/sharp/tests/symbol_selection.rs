//! Symbol-level merge runs on a fixture workspace (`ci-merge-runs-select-by-symbol-graph`).
//!
//! Each test builds a three-crate Cargo workspace in a git repository, commits
//! the repository's own `ci/select-packages.sh` and `ci/affected-packages.py`
//! as trunk, commits one change on a branch, and runs the path a CI merge run
//! takes: `select_packages` picks the package set, runs this build's `sharp
//! symbol-selection` (through `SHARP_BIN`) against real rust-analyzer, and
//! stores the symbol selection in the record. Where the test plan asks for
//! counts or misses, the fixture's own `cargo test` runs the package set, and
//! `ci/affected-packages.py --shadow-report` reads its log, as
//! `scripts/ci-gates.sh` does.
//!
//! The fixture:
//!
//! - `leaf`: trait `Greeter` with a default `greet`, private `private_helper`
//!   and `internal_sum`, `pub fn quad`, and a `macro_rules! sq`.
//! - `mid` (depends on leaf): `English` overrides `greet`, `Plain` keeps the
//!   default, `announce(&dyn Greeter)`, and `pub use leaf::quad` as
//!   `reexported_quad`. An integration test in `tests/flow.rs`.
//! - `top` (depends on mid and leaf): calls `announce` and `reexported_quad`.
//!
//! Needs rust-analyzer, cargo, git and python3. The CI image has all four.

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

const LEAF: &str = r#"//! Leaf.

/// A greeter.
pub trait Greeter {
    fn name(&self) -> String;
    fn greet(&self) -> String {
        format!("hello {}", self.name())
    }
}

macro_rules! sq {
    ($x:expr) => {
        $x * $x
    };
}

fn private_helper(x: u32) -> u32 {
    x * 2
}

#[allow(dead_code)]
fn only_named_in_a_string() -> u32 {
    7
}

fn internal_sum(xs: &[u32]) -> u32 {
    xs.iter().map(|x| private_helper(*x)).sum()
}

pub fn quad(x: u32) -> u32 {
    x * 4
}

pub fn square(x: u32) -> u32 {
    sq!(x)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_doubles() {
        assert_eq!(private_helper(2), 4);
    }

    #[test]
    fn internal_sum_works() {
        assert_eq!(internal_sum(&[1, 2]), 6);
    }

    #[test]
    fn quad_works() {
        assert_eq!(quad(1), 4);
    }

    #[test]
    fn square_works() {
        assert_eq!(square(3), 9);
    }

    #[test]
    fn unrelated() {
        assert_eq!(1 + 1, 2);
    }
}
"#;

const MID: &str = r#"use leaf::Greeter;

pub use leaf::quad as reexported_quad;

pub struct English;

impl Greeter for English {
    fn name(&self) -> String {
        "english".to_string()
    }
    fn greet(&self) -> String {
        format!("hi {}", self.name())
    }
}

pub struct Plain;

impl Greeter for Plain {
    fn name(&self) -> String {
        "plain".to_string()
    }
}

pub fn announce(g: &dyn Greeter) -> String {
    g.greet()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_greets() {
        assert_eq!(Plain.greet(), "hello plain");
    }

    #[test]
    fn mid_unrelated() {
        assert_eq!(2 + 2, 4);
    }
}
"#;

const MID_FLOW: &str = r#"#[test]
fn announce_plain() {
    assert_eq!(mid::announce(&mid::Plain), "hello plain");
}
"#;

const TOP: &str = r#"pub fn twice_quad(x: u32) -> u32 {
    mid::reexported_quad(x) * 2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn announces_english() {
        assert_eq!(mid::announce(&mid::English), "hi english");
    }

    #[test]
    fn twice_quad_works() {
        assert_eq!(twice_quad(1), 8);
    }

    #[test]
    fn top_unrelated() {
        assert_eq!(3 + 3, 6);
    }
}
"#;

/// Every test in the fixture: 5 in leaf, 2 + 1 in mid, 3 in top.
const FIXTURE_TESTS: usize = 11;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn run(dir: &Path, prog: &str, args: &[&str], envs: &[(&str, &str)]) -> (bool, String) {
    let out = Command::new(prog)
        .current_dir(dir)
        .args(args)
        .envs(envs.iter().copied())
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("CARGO_TARGET_DIR", dir.join("target"))
        .output()
        .unwrap_or_else(|e| panic!("{prog} does not run: {e}"));
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

fn must(dir: &Path, prog: &str, args: &[&str]) -> String {
    let (ok, text) = run(dir, prog, args, &[]);
    assert!(ok, "{prog} {args:?} failed:\n{text}");
    text
}

fn write(dir: &Path, rel: &str, text: &str) {
    let p = dir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

/// The fixture workspace, committed as `main` with the CI selector, and a
/// branch `change` checked out.
struct Fixture {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        support::require_rust_analyzer();
        support::require_cargo();
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("w");
        write(
            &dir,
            "Cargo.toml",
            "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\n",
        );
        for (name, deps) in [("leaf", ""), ("mid", "leaf"), ("top", "leaf mid")] {
            let mut manifest = format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n"
            );
            for d in deps.split_whitespace() {
                manifest.push_str(&format!("{d} = {{ path = \"../{d}\" }}\n"));
            }
            write(&dir, &format!("crates/{name}/Cargo.toml"), &manifest);
        }
        write(&dir, "crates/leaf/src/lib.rs", LEAF);
        write(&dir, "crates/mid/src/lib.rs", MID);
        write(&dir, "crates/mid/tests/flow.rs", MID_FLOW);
        write(&dir, "crates/top/src/lib.rs", TOP);
        write(
            &dir,
            ".forgectl.yaml",
            "trunk: main\nci:\n  profiles:\n    - name: docs\n      when_only: ['**/*.md', 'docs/**']\n      command: 'true'\n",
        );
        for f in ["ci/select-packages.sh", "ci/affected-packages.py"] {
            std::fs::create_dir_all(dir.join("ci")).unwrap();
            std::fs::copy(repo_root().join(f), dir.join(f)).unwrap();
        }
        write(&dir, ".gitignore", "target/\n");
        must(&dir, "cargo", &["generate-lockfile", "--offline", "-q"]);
        must(&dir, "git", &["init", "-q", "-b", "main"]);
        must(&dir, "git", &["add", "-A"]);
        must(&dir, "git", &["commit", "-q", "-m", "trunk"]);
        must(&dir, "git", &["checkout", "-q", "-b", "change"]);
        Fixture { _tmp: tmp, dir }
    }

    /// Replace `from` with `to` in `rel` and commit it on the branch.
    fn change(&self, rel: &str, from: &str, to: &str) {
        let p = self.dir.join(rel);
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains(from), "{rel} has no {from:?}");
        std::fs::write(&p, text.replacen(from, to, 1)).unwrap();
        self.commit();
    }

    fn commit(&self) {
        must(&self.dir, "git", &["commit", "-q", "-am", "change"]);
    }

    /// Run `select_packages` as `scripts/ci-gates.sh` does and return the
    /// selection record and the log.
    fn select(&self) -> (Value, String) {
        // SCOUT(ci-selector-includes-working-tree-and-runtime-readers) EDIT: record.json lands untracked inside the
        // fixture worktree. Once the changed set includes untracked files, the next case in the loop sees it as a
        // file in no package and selects everything. Write the record outside the worktree, or add it to .gitignore.
        let record = self.dir.join("record.json");
        let script = format!(
            "set -euo pipefail; . ci/select-packages.sh; packages=(leaf mid top); select_packages; cp \"$selection_json\" {}",
            record.display()
        );
        let sharp = env!("CARGO_BIN_EXE_sharp");
        let (ok, log) = run(
            &self.dir,
            "bash",
            &["-c", &script],
            &[("SHARP_BIN", sharp), ("CI_TRUNK", "main")],
        );
        assert!(ok, "select_packages failed:\n{log}");
        let rec: Value = serde_json::from_str(&std::fs::read_to_string(&record).unwrap())
            .unwrap_or_else(|e| panic!("record is not JSON: {e}\n{log}"));
        (rec, log)
    }

    fn metadata(&self) -> PathBuf {
        let out = must(
            &self.dir,
            "cargo",
            &[
                "metadata",
                "--format-version",
                "1",
                "--no-deps",
                "--offline",
            ],
        );
        let p = self.dir.join("meta.json");
        let json_start = out.find('{').expect("metadata JSON");
        std::fs::write(&p, &out[json_start..]).unwrap();
        p
    }

    /// `cargo test` with `args`, the log, as the CI gate captures it: cargo's
    /// `Running` lines (stderr) interleaved with the results (stdout).
    fn cargo_test(&self, args: &[&str]) -> String {
        let mut all = vec![
            "-c",
            "exec \"$@\" 2>&1",
            "sh",
            "cargo",
            "test",
            "--offline",
            "--no-fail-fast",
        ];
        all.extend_from_slice(args);
        run(&self.dir, "sh", &all, &[]).1
    }

    /// Store the shadow report for `log` in `record` and return the record.
    fn shadow(&self, record: &Value, log: &str) -> (Value, String) {
        let rec = self.dir.join("shadow-record.json");
        let lp = self.dir.join("test.log");
        std::fs::write(&rec, serde_json::to_string(record).unwrap()).unwrap();
        std::fs::write(&lp, log).unwrap();
        let meta = self.metadata();
        let selector = repo_root().join("ci/affected-packages.py");
        let (ok, out) = run(
            &self.dir,
            "python3",
            &[
                selector.to_str().unwrap(),
                "--shadow-report",
                "--record",
                rec.to_str().unwrap(),
                "--test-log",
                lp.to_str().unwrap(),
                "--metadata",
                meta.to_str().unwrap(),
            ],
            &[],
        );
        assert!(ok, "shadow report failed:\n{out}");
        (
            serde_json::from_str(&std::fs::read_to_string(&rec).unwrap()).unwrap(),
            out,
        )
    }
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap_or_else(|| panic!("not a list: {v}"))
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect()
}

fn package_selection(rec: &Value) -> Vec<String> {
    rec["packages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["selected"] == true)
        .map(|p| p["name"].as_str().unwrap().to_string())
        .collect()
}

fn executed(log: &str) -> usize {
    log.lines()
        .filter(|l| l.starts_with("test ") && (l.ends_with(" ok") || l.ends_with(" FAILED")))
        .count()
}

/// Test plan 1: a change to one private function runs only the tests that
/// call it, and the record shows the count against the package selection.
#[test]
fn a_private_function_change_runs_only_the_tests_that_reach_it() {
    let fx = Fixture::new();
    fx.change("crates/leaf/src/lib.rs", "    x * 2\n", "    x + x\n");
    let (rec, log) = fx.select();
    let sym = &rec["symbol_selection"];
    assert_eq!(sym["fallback"], false, "{sym:#}\n{log}");
    assert_eq!(sym["gates"], false, "shadow mode never gates");
    assert_eq!(package_selection(&rec), ["leaf", "mid", "top"], "{log}");
    assert_eq!(
        strings(&sym["selected_tests"]),
        [
            "leaf/src/lib.rs::tests::helper_doubles",
            "leaf/src/lib.rs::tests::internal_sum_works"
        ],
        "the direct caller and the one through the private `internal_sum`: {sym:#}"
    );
    assert_eq!(strings(&sym["selected_packages"]), ["leaf"]);
    assert!(
        log.contains("symbol selection (shadow): 2 tests in 1 packages"),
        "{log}"
    );

    // The package run, as CI runs it, and the shadow report's counts.
    let pkg_log = fx.cargo_test(&["-p", "leaf", "-p", "mid", "-p", "top"]);
    assert_eq!(executed(&pkg_log), FIXTURE_TESTS, "{pkg_log}");
    let (rec, report) = fx.shadow(&rec, &pkg_log);
    let diff = &rec["symbol_selection"]["shadow_diff"];
    assert_eq!(diff["package_test_count"], FIXTURE_TESTS, "{report}");
    assert_eq!(diff["symbol_test_count"], 2, "{report}");
    assert_eq!(diff["misses"], serde_json::json!([]), "{report}");
    assert_eq!(diff["selected_not_seen"], serde_json::json!([]), "{report}");
    assert!(
        report.contains(
            "package selection executed 11 tests, 0 failed; the symbol selection names 2 of them"
        ),
        "{report}"
    );

    // The recorded cargo arguments run exactly those tests and no others.
    let mut ran = 0;
    for args in sym["cargo_test_args"].as_array().unwrap() {
        let args = strings(args);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = fx.cargo_test(&args);
        ran += executed(&out);
        assert!(out.contains("test tests::helper_doubles ... ok"), "{out}");
    }
    assert_eq!(
        ran, 2,
        "the symbol selection runs 2 of {FIXTURE_TESTS} tests"
    );
}

/// Test plan 2: a change to a public trait method runs the tests of every
/// crate that implements or calls it.
#[test]
fn a_trait_method_change_reaches_implementing_and_calling_crates() {
    let fx = Fixture::new();
    fx.change(
        "crates/leaf/src/lib.rs",
        "format!(\"hello {}\", self.name())",
        "format!(\"{} {}\", \"hello\", self.name())",
    );
    let (rec, log) = fx.select();
    let sym = &rec["symbol_selection"];
    assert_eq!(sym["fallback"], false, "{sym:#}\n{log}");
    let tests = strings(&sym["selected_tests"]);
    for t in [
        // mid implements Greeter and calls the default `greet` on `Plain`.
        "mid/src/lib.rs::tests::plain_greets",
        // mid's integration test calls it through `announce(&dyn Greeter)`.
        "mid/tests/flow.rs::announce_plain",
        // top calls it through `mid::announce`, another crate away.
        "top/src/lib.rs::tests::announces_english",
    ] {
        assert!(tests.contains(&t.to_string()), "{t} missing from {tests:?}");
    }
    for t in [
        "leaf/src/lib.rs::tests::unrelated",
        "top/src/lib.rs::tests::twice_quad_works",
    ] {
        assert!(
            !tests.contains(&t.to_string()),
            "{t} does not reach greet: {tests:?}"
        );
    }
    // Every selected test, doctests aside, is in mid or top. `announce` is
    // `pub`, so the doctests of the selected packages are named too.
    for t in &tests {
        assert!(
            t.starts_with("mid/") || t.starts_with("top/") || t.ends_with("/doc"),
            "{t} is outside the implementing and calling crates"
        );
    }
    assert_eq!(sym["doctests"], true);
    let args = sym["cargo_test_args"].to_string();
    assert!(args.contains("\"--test\",\"flow\""), "{args}");
}

/// Criterion 1, re-exports: a body change to a `pub` function reaches a test
/// in another crate that calls it through `pub use`, and adds doctests.
#[test]
fn a_change_reaches_callers_through_a_reexport() {
    let fx = Fixture::new();
    fx.change("crates/leaf/src/lib.rs", "    x * 4\n", "    x << 2\n");
    let (rec, log) = fx.select();
    let sym = &rec["symbol_selection"];
    assert_eq!(sym["fallback"], false, "{sym:#}\n{log}");
    let tests = strings(&sym["selected_tests"]);
    assert!(
        tests.contains(&"leaf/src/lib.rs::tests::quad_works".to_string()),
        "{tests:?}"
    );
    assert!(
        tests.contains(&"top/src/lib.rs::tests::twice_quad_works".to_string()),
        "top calls `mid::reexported_quad`: {tests:?}"
    );
    assert_eq!(
        sym["doctests"], true,
        "a pub item can be reached by a doctest"
    );
    assert!(tests.contains(&"mid/doc".to_string()), "{tests:?}");
}

/// Test plan 3, the defeat run: a test reached only through a trait impl in
/// another crate breaks. The symbol selection catches it, and with the
/// trait-impl edges dropped the shadow report names the miss.
#[test]
fn dropping_trait_impl_edges_is_named_as_a_miss_by_the_shadow_report() {
    let fx = Fixture::new();
    // `top`'s `announces_english` reaches `English::greet` only through
    // `announce(&dyn Greeter)`, which names the trait's method, never the impl.
    fx.change(
        "crates/mid/src/lib.rs",
        "format!(\"hi {}\"",
        "format!(\"hey {}\"",
    );
    let (rec, log) = fx.select();
    let sym = &rec["symbol_selection"];
    assert_eq!(sym["fallback"], false, "{sym:#}\n{log}");
    let broken = "top/src/lib.rs::tests::announces_english";
    assert!(
        strings(&sym["selected_tests"]).contains(&broken.to_string()),
        "{sym:#}"
    );
    assert_eq!(package_selection(&rec), ["mid", "top"]);

    let pkg_log = fx.cargo_test(&["-p", "mid", "-p", "top"]);
    assert!(
        pkg_log.contains("test tests::announces_english ... FAILED"),
        "{pkg_log}"
    );
    let (shadowed, report) = fx.shadow(&rec, &pkg_log);
    let diff = &shadowed["symbol_selection"]["shadow_diff"];
    assert_eq!(
        diff["package_failures"],
        serde_json::json!([broken]),
        "{report}"
    );
    assert_eq!(diff["misses"], serde_json::json!([]), "{report}");

    // The same diff, with trait-impl edges dropped.
    let meta = fx.metadata();
    let (ok, out) = run(
        &fx.dir,
        env!("CARGO_BIN_EXE_sharp"),
        &[
            "symbol-selection",
            "--base",
            "main",
            "--metadata",
            meta.to_str().unwrap(),
            "--drop-trait-impls",
        ],
        &[],
    );
    assert!(ok, "{out}");
    let defeat_json = fx.dir.join("defeat.json");
    std::fs::write(&defeat_json, &out).unwrap();
    let record = fx.dir.join("defeat-record.json");
    let mut base_record = rec.clone();
    base_record
        .as_object_mut()
        .unwrap()
        .remove("symbol_selection");
    std::fs::write(&record, base_record.to_string()).unwrap();
    let selector = repo_root().join("ci/affected-packages.py");
    must(
        &fx.dir,
        "python3",
        &[
            selector.to_str().unwrap(),
            "--attach-symbol",
            defeat_json.to_str().unwrap(),
            "--record",
            record.to_str().unwrap(),
        ],
    );
    let defeated: Value = serde_json::from_str(&std::fs::read_to_string(&record).unwrap()).unwrap();
    assert_eq!(defeated["symbol_selection"]["trait_impl_edges"], false);
    assert!(
        !strings(&defeated["symbol_selection"]["selected_tests"]).contains(&broken.to_string()),
        "without trait-impl edges the walk cannot reach {broken}: {defeated:#}"
    );
    let (defeated, report) = fx.shadow(&defeated, &pkg_log);
    assert_eq!(
        defeated["symbol_selection"]["shadow_diff"]["misses"],
        serde_json::json!([broken]),
        "{report}"
    );
    assert!(
        report.contains(&format!(
            "misses (failing tests the symbol selection does not name): {broken}"
        )),
        "{report}"
    );
}

/// Test plan 4: a macro change falls back to the package set, and the run
/// record says why.
#[test]
fn a_macro_change_falls_back_to_the_package_set_with_the_reason() {
    let fx = Fixture::new();
    fx.change(
        "crates/leaf/src/lib.rs",
        "        $x * $x\n",
        "        ($x) * ($x)\n",
    );
    let (rec, log) = fx.select();
    let sym = &rec["symbol_selection"];
    assert_eq!(sym["fallback"], true, "{sym:#}");
    let why = sym["fallback_reason"].as_str().unwrap();
    assert_eq!(why, "macro change: `sq` in crates/leaf/src/lib.rs", "{log}");
    assert_eq!(strings(&sym["selected_packages"]), package_selection(&rec));
    assert!(
        log.contains("symbol selection (shadow): falls back to the package set: macro change"),
        "{log}"
    );
    // A fallback names every test the package run ran: no miss is possible.
    let pkg_log = fx.cargo_test(&["-p", "leaf", "-p", "mid", "-p", "top"]);
    let (shadowed, _) = fx.shadow(&rec, &pkg_log);
    let diff = &shadowed["symbol_selection"]["shadow_diff"];
    assert_eq!(diff["symbol_test_count"], diff["package_test_count"]);
}

/// Criterion 2 and 4: the other changes it cannot place fall back with a
/// reason: an item rust-analyzer finds no use of (reached by a macro, a path
/// in a string or FFI), a public signature, a cfg, a trait signature and a
/// TypeScript file. A private body change in a file whose other items are
/// `pub` stays placed.
#[test]
fn unplaceable_changes_fall_back_and_placeable_ones_do_not() {
    let fx = Fixture::new();
    // A private body change next to `pub` items is placed exactly.
    fx.change(
        "crates/leaf/src/lib.rs",
        "xs.iter().map(|x| private_helper(*x)).sum()",
        "xs.iter().map(|x| private_helper(*x)).fold(0, |a, b| a + b)",
    );
    let (rec, _) = fx.select();
    assert_eq!(rec["symbol_selection"]["fallback"], false, "{rec:#}");
    assert_eq!(
        strings(&rec["symbol_selection"]["selected_tests"]),
        ["leaf/src/lib.rs::tests::internal_sum_works"]
    );

    let cases: &[(&str, &str, &str, &str)] = &[
        (
            "crates/leaf/src/lib.rs",
            "    7\n",
            "    8\n",
            "no use of `only_named_in_a_string` found in crates/leaf/src/lib.rs",
        ),
        (
            "crates/leaf/src/lib.rs",
            "pub fn quad(x: u32) -> u32",
            "pub fn quad(x: u32) -> u64",
            "public API change: the signature of `pub` `quad`",
        ),
        (
            "crates/mid/src/lib.rs",
            "pub fn announce(g: &dyn Greeter) -> String {\n    g.greet()",
            "pub fn announce(g: &dyn Greeter) -> String {\n    #[cfg(unix)]\n    let _ = 1;\n    g.greet()",
            "cfg change in `announce`",
        ),
        (
            "crates/leaf/src/lib.rs",
            "fn name(&self) -> String;",
            "fn name(&self) -> String where Self: Sized;",
            "trait signature change",
        ),
    ];
    for (file, from, to, want) in cases {
        must(&fx.dir, "git", &["checkout", "-q", "-B", "change", "main"]);
        fx.change(file, from, to);
        let (rec, log) = fx.select();
        let sym = &rec["symbol_selection"];
        assert_eq!(sym["fallback"], true, "{want}: {sym:#}\n{log}");
        let why = sym["fallback_reason"].as_str().unwrap();
        assert!(why.contains(want), "want {want:?}, got {why:?}");
    }

    // TypeScript falls back to the package set (criterion 4).
    must(&fx.dir, "git", &["checkout", "-q", "-B", "change", "main"]);
    write(&fx.dir, "crates/leaf/web/app.ts", "export {}\n");
    must(&fx.dir, "git", &["add", "-A"]);
    fx.commit();
    must(&fx.dir, "git", &["checkout", "-q", "-B", "base2"]);
    must(&fx.dir, "git", &["checkout", "-q", "-B", "change"]);
    write(&fx.dir, "crates/leaf/web/app.ts", "export const a = 1;\n");
    std::fs::write(
        fx.dir.join("crates/leaf/src/lib.rs"),
        LEAF.replace("    x * 2\n", "    x + x\n"),
    )
    .unwrap();
    fx.commit();
    let meta = fx.metadata();
    let (ok, out) = run(
        &fx.dir,
        env!("CARGO_BIN_EXE_sharp"),
        &[
            "symbol-selection",
            "--base",
            "base2",
            "--metadata",
            meta.to_str().unwrap(),
        ],
        &[],
    );
    assert!(ok, "{out}");
    let sel: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(sel["fallback"], true, "{sel:#}");
    assert!(
        sel["fallback_reason"]
            .as_str()
            .unwrap()
            .starts_with("TypeScript change: crates/leaf/web/app.ts"),
        "{sel:#}"
    );
}
