//! The repository scan for a retired software seal (feature
//! `ccsd-software-seal-retired`, ADR 0005 "Owner decision, 12 December 2026").
//!
//! Every `ccsd` start with `--store` in the test code of melt, platform and
//! ccsd names `--seal-service`, unless the code is behind the test-only
//! feature `test-software-seal`. The scan reads the source text, so it runs
//! no process. Evidence tier: static.
//!
//! What counts as test code: a file under a `tests` directory, a file named
//! `tests.rs` or `*_tests.rs`, and the part of any other file from its first
//! `#[cfg(test)]` on. The unit tests of `ccsd`'s flag parser
//! (`src/programs/ccsd/tests.rs`) start no process and are not read. What counts
//! as a start: a function whose body holds the literal `"--store"` and
//! `--allow-uid`, the flag only the `ccsd` daemon takes (so `ccsd-ctl restore
//! --store` and `ccsd-approver roster --store` are not starts). It passes
//! when the same function names
//! `--seal-service`, or calls a function of the scanned code whose body names
//! it (a support helper that adds the seal flags). Exempt: a file with the
//! inner attribute `#![cfg(feature = "test-software-seal")]`, a function with
//! `cfg(feature = "test-software-seal")`, and a function that holds the
//! marker comment `software-seal-scan: expects a refusal` because it starts
//! `ccsd` without a seal service to see it refuse.
//!
//! NOT PROVEN: a start built from flags the scan cannot read as text, such as
//! a flag list read from a file. The process tests of each fixture prove the
//! starts run.
//!
//! - `no_ccsd_start_in_test_code_lacks_a_seal_service`
//! - `defeat_run_the_scan_finds_a_planted_start_without_a_seal_service`

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const GATE: &str = "#![cfg(feature = \"test-software-seal\")]";
const FN_GATE: &str = "cfg(feature = \"test-software-seal\")";
const MARKER: &str = "software-seal-scan: expects a refusal";
const STORE: &str = "\"--store\"";
const SERVICE: &str = "--seal-service";
const DAEMON: &str = "--allow-uid";
/// The flag parser's unit tests: they parse, and start nothing.
const PARSER_TESTS: &str = "ccsd/crates/core/src/programs/ccsd/tests.rs";

fn repo_root() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("../../..")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if p.is_dir() {
            if !matches!(name.as_str(), "target" | "node_modules" | ".git") {
                rust_files(&p, out);
            }
        } else if name.ends_with(".rs") {
            out.push(p);
        }
    }
}

/// The test code of one file, or `None` when it has none.
fn test_part<'a>(path: &Path, text: &'a str) -> Option<&'a str> {
    let name = path.file_name()?.to_string_lossy();
    let in_tests = path.components().any(|c| c.as_os_str() == "tests");
    if in_tests || name == "tests.rs" || name.ends_with("_tests.rs") {
        return Some(text);
    }
    text.find("#[cfg(test)]").map(|i| &text[i..])
}

/// The functions of a text: each from its `fn` line to the next one.
fn chunks(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        let t = line.trim_start();
        let t = t.strip_prefix("pub(crate) ").unwrap_or(t);
        let t = t.strip_prefix("pub(super) ").unwrap_or(t);
        let t = t.strip_prefix("pub ").unwrap_or(t);
        let t = t.strip_prefix("async ").unwrap_or(t);
        if let Some(rest) = t.strip_prefix("fn ") {
            let name: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            out.push((name, String::new()));
        }
        if let Some((_, body)) = out.last_mut() {
            body.push_str(line);
            body.push('\n');
        } else {
            out.push((String::new(), format!("{line}\n")));
        }
    }
    out
}

/// One file to scan: its path and its test code.
struct Source {
    path: PathBuf,
    text: String,
}

/// The functions that name `--seal-service`, by name: the helpers a start may
/// call instead of naming the flag itself. Short or common names are left out,
/// so a call to an unrelated `start` never passes for one.
fn sealing_helpers(sources: &[Source]) -> BTreeSet<String> {
    let common = ["restore", "daemon", "command", "try_start", "start_with"];
    sources
        .iter()
        .flat_map(|s| chunks(&s.text))
        .filter(|(name, body)| {
            name.len() >= 8 && !common.contains(&name.as_str()) && body.contains(SERVICE)
        })
        .map(|(name, _)| name)
        .collect()
}

/// Every start in `sources` with `--store` and no seal service, as
/// `path: fn name`.
fn findings(sources: &[Source]) -> Vec<String> {
    let helpers = sealing_helpers(sources);
    let mut out = Vec::new();
    for s in sources {
        if s.text.contains(GATE) || s.path == Path::new(PARSER_TESTS) {
            continue;
        }
        for (name, body) in chunks(&s.text) {
            if !body.contains(STORE)
                || !body.contains(DAEMON)
                || body.contains(SERVICE)
                || body.contains(FN_GATE)
                || body.contains(MARKER)
            {
                continue;
            }
            let calls_helper = helpers.iter().any(|h| body.contains(&format!("{h}(")));
            if !calls_helper {
                out.push(format!("{}: fn {name}", s.path.display()));
            }
        }
    }
    out
}

fn scanned() -> Vec<Source> {
    let root = repo_root();
    let mut files = Vec::new();
    for top in ["melt", "platform", "ccsd"] {
        rust_files(&root.join(top), &mut files);
    }
    files.sort();
    let mut out = Vec::new();
    for path in files {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Some(t) = test_part(&path, &text) {
            out.push(Source {
                path: path.strip_prefix(&root).unwrap_or(&path).to_path_buf(),
                text: t.to_string(),
            });
        }
    }
    out
}

#[test]
fn no_ccsd_start_in_test_code_lacks_a_seal_service() {
    let sources = scanned();
    assert!(
        sources.len() > 100,
        "the scan read only {} files: is the repository root right?",
        sources.len()
    );
    // The scan reaches each tree it names.
    for top in ["melt/", "platform/", "ccsd/"] {
        assert!(
            sources
                .iter()
                .any(|s| s.path.to_string_lossy().starts_with(top)),
            "no test code read under {top}"
        );
    }
    let found = findings(&sources);
    assert!(
        found.is_empty(),
        "a ccsd start with --store and no --seal-service outside code behind \
         test-software-seal:\n{}",
        found.join("\n")
    );
}

/// Defeat run. A planted fixture that starts `ccsd` with `--store` and no
/// `--seal-service` is found, so the scan above would fail on it. The same
/// fixture behind the feature, with the seal flag, or through a helper that
/// adds it is not.
#[test]
fn defeat_run_the_scan_finds_a_planted_start_without_a_seal_service() {
    let planted = |text: &str| Source {
        path: PathBuf::from("melt/crates/melt-cli/tests/planted.rs"),
        text: text.to_string(),
    };
    let bare = "fn start(store: &Path) {\n    Command::new(ccsd_bin()).args([\"--allow-uid\", \"1\", \"--store\", \"s\", \"--create-store\"]);\n}\n";
    assert_eq!(
        findings(&[planted(bare)]),
        vec!["melt/crates/melt-cli/tests/planted.rs: fn start".to_string()]
    );
    let sealed = bare.replace(
        "\"--create-store\"",
        "\"--create-store\", \"--seal-service\", \"x\"",
    );
    assert!(findings(&[planted(&sealed)]).is_empty());
    let gated = format!("{GATE}\n{bare}");
    assert!(findings(&[planted(&gated)]).is_empty());
    // `ccsd-ctl restore --store` is not a daemon start.
    let ctl = bare.replace("\"--allow-uid\", \"1\", ", "");
    assert!(findings(&[planted(&ctl)]).is_empty());
    let helper =
        "fn seal_flags_for(s: &Seal) -> Vec<String> {\n    vec![\"--seal-service\".into()]\n}\n";
    let through = bare.replace("]);", "]).args(seal_flags_for(&s));");
    assert!(findings(&[planted(&format!("{helper}{through}"))]).is_empty());
    // Production code outside a test part is not scanned.
    let src = Path::new("melt/crates/melt-cli/src/planted.rs");
    assert!(test_part(src, bare).is_none());
    assert!(test_part(src, &format!("#[cfg(test)]\nmod t {{\n{bare}}}")).is_some());
}
