//! `ctl-flow-delete-dead-engines-and-rename-traits`: step 2 of the control flow
//! design. `forge-flow` has one driver, `run_to_completion`, and under `ctl/`
//! the name `StepRunner` and the name `StepExecutor` each declare one item.
//!
//! The scanner reads every `.rs` file under `ctl/` at test time. It is run
//! over planted sources too, so a scanner that stopped seeing a collision or a
//! revival would turn the defeat test red.

use std::path::{Path, PathBuf};

/// Identifiers whose return means a deleted engine path came back.
const DELETED: [&str; 3] = ["FlowExecutor", "run_scheduled", "run_jobs_sequential"];

const MIN_FILES: usize = 100;
const STEP_RUNNER_HOME: &str = "crates/core/src/flow_run.rs";
const STEP_EXECUTOR_HOME: &str = "crates/core/src/step.rs";

fn ctl_root() -> PathBuf {
    PathBuf::from(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
}

/// A source file: its path relative to `ctl/` with `/` separators, and its text.
type Source = (String, String);

fn collect(dir: &Path, root: &Path, out: &mut Vec<Source>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .map(|e| e.expect("directory entry").path())
        .collect();
    entries.sort();
    for path in entries {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if path.is_dir() {
            if name == "target" || name.starts_with('.') {
                continue;
            }
            collect(&path, root, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            let rel = path
                .strip_prefix(root)
                .expect("under ctl/")
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
            out.push((rel, text));
        }
    }
}

/// Every `.rs` file under `ctl/` except `target/`, with the guard that a wrong
/// root cannot pass by finding nothing.
fn ctl_sources() -> Vec<Source> {
    let root = ctl_root();
    let mut out = Vec::new();
    collect(&root, &root, &mut out);
    assert!(
        out.len() >= MIN_FILES,
        "the scan reached only {} .rs files under {}: the root is wrong",
        out.len(),
        root.display()
    );
    assert!(
        out.iter().any(|(p, _)| p == STEP_RUNNER_HOME),
        "the scan did not find {STEP_RUNNER_HOME}: the root is wrong"
    );
    out
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Whether `text` holds `ident` as a whole identifier.
fn mentions(text: &str, ident: &str) -> bool {
    let mut from = 0;
    while let Some(i) = text[from..].find(ident) {
        let start = from + i;
        let end = start + ident.len();
        let before = text[..start].chars().next_back();
        let after = text[end..].chars().next();
        if !before.is_some_and(is_ident_char) && !after.is_some_and(is_ident_char) {
            return true;
        }
        from = end;
    }
    false
}

/// The files that declare a trait, struct, or enum named `name`, one entry per
/// declaration.
fn declarations_of(sources: &[Source], name: &str) -> Vec<String> {
    let mut found = Vec::new();
    for (path, text) in sources {
        for line in text.lines() {
            let line = line.trim_start();
            if line.starts_with("//") {
                continue;
            }
            let mut tokens = line.split_whitespace().peekable();
            while let Some(t) = tokens.peek() {
                if *t == "pub" || (t.starts_with("pub(") && t.ends_with(')')) {
                    tokens.next();
                } else {
                    break;
                }
            }
            let (Some(kw), Some(declared)) = (tokens.next(), tokens.next()) else {
                continue;
            };
            if !matches!(kw, "trait" | "struct" | "enum") {
                continue;
            }
            let declared: String = declared.chars().take_while(|c| is_ident_char(*c)).collect();
            if declared == name {
                found.push(path.clone());
            }
        }
    }
    found
}

/// The files that mention a deleted identifier, as `path: name`. The test's
/// own file is excluded.
fn revivals(sources: &[Source]) -> Vec<String> {
    let mut found = Vec::new();
    for (path, text) in sources {
        if path == "tests/flow_engine_names.rs" {
            continue;
        }
        for name in DELETED {
            if mentions(text, name) {
                found.push(format!("{path}: {name}"));
            }
        }
    }
    found
}

#[test]
fn deleted_engine_paths_stay_deleted() {
    let found = revivals(&ctl_sources());
    assert!(
        found.is_empty(),
        "a deleted flow engine path is back: {found:?}"
    );
}

#[test]
fn step_runner_is_declared_once() {
    let found = declarations_of(&ctl_sources(), "StepRunner");
    assert_eq!(
        found,
        [STEP_RUNNER_HOME],
        "StepRunner must be declared once, in {STEP_RUNNER_HOME}"
    );
}

#[test]
fn step_executor_is_declared_once() {
    let found = declarations_of(&ctl_sources(), "StepExecutor");
    assert_eq!(
        found,
        [STEP_EXECUTOR_HOME],
        "StepExecutor must be declared once, in {STEP_EXECUTOR_HOME}"
    );
}

#[test]
fn renamed_items_exist_once() {
    let sources = ctl_sources();
    for name in [
        "AttemptStepRuntime",
        "ContextStepExecutor",
        "ContextStepRunner",
    ] {
        let found = declarations_of(&sources, name);
        assert_eq!(
            found.len(),
            1,
            "{name} must be declared once, found {found:?}"
        );
    }
}

#[test]
fn docs_do_not_say_the_dead_paths_exist() {
    // The scan guard also runs here, so every test in this file proves its root.
    let _ = ctl_sources();
    let docs = ctl_root().join("docs");
    let read = |rel: &str| {
        let p = docs.join(rel);
        std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("cannot read {}: {e}", p.display()))
    };
    let architecture = read("architecture.md");
    for name in DELETED {
        assert!(
            !architecture.contains(name),
            "docs/architecture.md names {name}"
        );
    }
    for rel in [
        "technical/statemachine-dsl-unification.md",
        "technical/control-flow-problem-definition.md",
    ] {
        for line in read(rel).lines().filter(|l| l.contains("FlowExecutor")) {
            assert!(
                line.contains("deleted") || line.contains("removed"),
                "{rel} names FlowExecutor without saying it is deleted or removed: {line}"
            );
        }
    }
}

#[test]
fn the_scanner_catches_a_planted_collision_and_a_planted_revival() {
    let planted: Vec<Source> = vec![
        (
            "planted/a.rs".into(),
            "pub trait StepRunner: Send {}\n".into(),
        ),
        (
            "planted/b.rs".into(),
            "    pub(crate) struct StepExecutor<'a> { x: &'a u8 }\n".into(),
        ),
        (
            "planted/c.rs".into(),
            "pub fn run_scheduled() {}\n// a comment about FlowExecutor\n".into(),
        ),
        (
            "planted/d.rs".into(),
            "// pub trait StepRunner is only a comment here\nfn run_scheduled_later() {}\n".into(),
        ),
    ];
    assert_eq!(declarations_of(&planted, "StepRunner"), ["planted/a.rs"]);
    assert_eq!(declarations_of(&planted, "StepExecutor"), ["planted/b.rs"]);
    assert_eq!(
        revivals(&planted),
        [
            "planted/c.rs: FlowExecutor".to_string(),
            "planted/c.rs: run_scheduled".to_string()
        ]
    );
}
