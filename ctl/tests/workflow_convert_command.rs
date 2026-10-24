//! `forgectl workflow-convert` (`workflow-converter-preview`): it converts a
//! legacy workflow with a diff and an equivalence proof, and a preview writes
//! nothing at all. "Nothing" is tested by snapshotting every file under the
//! scratch root, which holds the workflow, the store path, HOME, the state
//! directory and TMPDIR, before and after.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Output;

use crate::support;

const LEGACY: &str = "\
# a legacy flow
name: demo
steps:
  - id: build
    run: cargo +${{ matrix.tc }} build
    strategy:
      matrix:
        tc: [stable, nightly]
  - id: test
    run: cargo test
";

const NOT_PROVABLE: &str = "\
name: bad
steps:
  - id: show
    run: echo '${{ matrix.v }}'
    strategy:
      matrix:
        v: [a]
";

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("fctl-wfconv-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for d in ["home", "state", "tmp", "work"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    root
}

/// Every path under `root` with its content (or a marker for a directory).
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(&dir).unwrap().flatten() {
            let p = e.path();
            if e.file_type().unwrap().is_dir() {
                stack.push(p.clone());
                out.insert(p, None);
            } else {
                out.insert(p.clone(), Some(std::fs::read(&p).unwrap()));
            }
        }
    }
    out
}

fn run(root: &Path, args: &[&str]) -> Output {
    run_caps(root, None, args)
}

fn run_caps(root: &Path, caps: Option<&str>, args: &[&str]) -> Output {
    let mut cmd = crate::support::forgectl();
    cmd.current_dir(root.join("work"))
        .arg("--db")
        .arg(root.join("store.plan"))
        .args(args)
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_TRUNK")
        .env_remove("FORGECTL_DB")
        .env_remove("FLOWD_BIN")
        .env_remove("FLOWD_CONFIG")
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("home"))
        .env("TMPDIR", root.join("tmp"))
        .env("FORGECTL_STATE_DIR", root.join("state"))
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key());
    if let Some(c) = caps {
        cmd.env("FORGECTL_CAPS", c);
    }
    cmd.output().expect("the forgectl binary must be runnable")
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn put(root: &Path, name: &str, text: &str) -> String {
    let p = root.join("work").join(name);
    std::fs::write(&p, text).unwrap();
    p.display().to_string()
}

#[test]
fn preview_and_the_default_write_nothing() {
    let root = scratch("preview");
    let wf = put(&root, "ci.yml", LEGACY);
    let before = snapshot(&root);
    for args in [
        vec!["workflow-convert", &wf, "--preview"],
        vec!["workflow-convert", &wf],
        vec!["workflow-convert", &wf, "--preview", "--json"],
        vec!["workflow-convert", &wf, "--emit"],
    ] {
        let o = run(&root, &args);
        assert!(o.status.success(), "{args:?}: {}", err(&o));
        assert_eq!(snapshot(&root), before, "{args:?} changed the tree");
        assert!(
            !root.join("store.plan").exists(),
            "{args:?} created a plan store"
        );
    }
    let o = run(&root, &["workflow-convert", &wf, "--preview"]);
    let said = out(&o);
    assert!(said.contains("equivalent (3 steps compared)"), "{said}");
    assert!(
        said.contains("Preview only: nothing was written."),
        "{said}"
    );
    assert!(
        said.contains("+format_version: 1\n+mode: routed\n"),
        "{said}"
    );
    assert_eq!(
        std::fs::read_to_string(&wf).unwrap(),
        LEGACY,
        "the source must not change"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn emit_and_json_carry_the_new_grammar() {
    let root = scratch("emit");
    let wf = put(&root, "ci.yml", LEGACY);
    let emitted = out(&run(&root, &["workflow-convert", &wf, "--emit"]));
    assert!(
        emitted.starts_with("# a legacy flow\nformat_version: 1\nmode: routed\nname: demo\n"),
        "{emitted}"
    );
    let j: serde_json::Value =
        serde_json::from_str(&out(&run(&root, &["workflow-convert", &wf, "--json"]))).unwrap();
    assert_eq!(j["equivalent"], true);
    assert_eq!(j["converted"], emitted);
    assert_eq!(j["written"], serde_json::Value::Null);
    assert_eq!(j["steps_compared"], 3);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_conversion_that_cannot_be_proven_is_refused_and_writes_nothing() {
    let root = scratch("refuse");
    let wf = put(&root, "bad.yml", NOT_PROVABLE);
    let target = root.join("work").join("bad.v1.yml");
    let before = snapshot(&root);
    for extra in [vec![], vec!["--write", target.to_str().unwrap()]] {
        let mut args = vec!["workflow-convert", wf.as_str()];
        args.extend(extra);
        let o = run(&root, &args);
        assert!(!o.status.success(), "{args:?}");
        assert!(
            err(&o).contains("refused") && err(&o).contains("single quotes"),
            "{}",
            err(&o)
        );
        assert_eq!(snapshot(&root), before);
    }
    assert!(!target.exists());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn write_creates_a_new_file_and_never_overwrites() {
    let root = scratch("write");
    let wf = put(&root, "ci.yml", LEGACY);
    let new = root.join("work").join("ci.v1.yml");
    let o = run(
        &root,
        &["workflow-convert", &wf, "--write", new.to_str().unwrap()],
    );
    assert!(o.status.success(), "{}", err(&o));
    let emitted = out(&run(&root, &["workflow-convert", &wf, "--emit"]));
    assert_eq!(std::fs::read_to_string(&new).unwrap(), emitted);
    assert!(out(&o).contains("Wrote "), "{}", out(&o));
    assert_eq!(
        std::fs::read_to_string(&wf).unwrap(),
        LEGACY,
        "the source must not change"
    );

    // A second write to the same path, and a write over the source, are refused.
    for victim in [&new, &PathBuf::from(&wf)] {
        let before = snapshot(&root);
        let o = run(
            &root,
            &["workflow-convert", &wf, "--write", victim.to_str().unwrap()],
        );
        assert!(!o.status.success());
        assert!(err(&o).contains("refusing to overwrite"), "{}", err(&o));
        assert_eq!(snapshot(&root), before);
    }
    // A versioned file is not converted again.
    let o = run(&root, &["workflow-convert", new.to_str().unwrap()]);
    assert!(
        !o.status.success() && err(&o).contains("already versioned"),
        "{}",
        err(&o)
    );

    // A missing parent directory is an error, not a created directory.
    let deep = root.join("work").join("no-such-dir").join("x.yml");
    let o = run(
        &root,
        &["workflow-convert", &wf, "--write", deep.to_str().unwrap()],
    );
    assert!(!o.status.success());
    assert!(!root.join("work").join("no-such-dir").exists());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn preview_and_write_cannot_be_combined() {
    let root = scratch("conflict");
    let wf = put(&root, "ci.yml", LEGACY);
    let new = root.join("work").join("x.yml");
    let o = run(
        &root,
        &[
            "workflow-convert",
            &wf,
            "--preview",
            "--write",
            new.to_str().unwrap(),
        ],
    );
    assert!(!o.status.success());
    assert!(!new.exists());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn it_is_ungated_so_the_read_only_posture_can_run_it() {
    let root = scratch("ungated");
    let wf = put(&root, "ci.yml", LEGACY);
    // Empty `$FORGECTL_CAPS` grants nothing.
    let o = run_caps(&root, Some(""), &["workflow-convert", &wf, "--preview"]);
    assert!(o.status.success(), "{}", err(&o));
    let caps = out(&run_caps(&root, Some(""), &["show-capabilities"]));
    let line = caps.lines().find(|l| l.contains("workflow-convert"));
    assert!(
        line.is_none(),
        "an ungated command is not listed under a capability:\n{caps}"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_real_github_workflow_and_the_repositorys_flows_convert_through_the_binary() {
    let root = scratch("repo");
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    let before = snapshot(&root);
    // The workflow is a fixture, not a live workflow: the repository's former
    // .github/workflows/ci.yml, kept unchanged after `ctl-remove-gh-actions`.
    let (wf_dir, flow_dir) = (
        repo.join("crates/flow/src/convert_fixtures/ok"),
        repo.join("flows"),
    );
    let (wf_before, flow_before) = (snapshot(&wf_dir), snapshot(&flow_dir));
    // `flows/monorepo-development.yaml` was here until
    // `ctl-retire-monorepo-development-flow` deleted it; the monorepo's one
    // development flow, `ci/workctl-flows/develop-feature.yaml`, is held to
    // the parser by `workctl/tests/development_flow.rs` instead, which
    // registers it through the real binary.
    for rel in [
        "crates/flow/src/convert_fixtures/ok/github_actions_ci.yml",
        "flows/meta-improve.yaml",
    ] {
        let f = repo.join(rel);
        let o = run(
            &root,
            &["workflow-convert", f.to_str().unwrap(), "--preview"],
        );
        assert!(o.status.success(), "{rel}: {}", err(&o));
        assert!(out(&o).contains("+format_version: 1"), "{rel}: {}", out(&o));
    }
    assert_eq!(snapshot(&root), before);
    assert_eq!(
        snapshot(&wf_dir),
        wf_before,
        "a preview wrote beside a real workflow"
    );
    assert_eq!(
        snapshot(&flow_dir),
        flow_before,
        "a preview wrote beside a real flow"
    );
    let _ = std::fs::remove_dir_all(root);
}
