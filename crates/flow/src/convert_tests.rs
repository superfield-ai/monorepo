// Converter tests: every workflow fixture converts with proven equivalence,
// non-equivalent conversions are refused by name, and the pure core touches
// nothing on disk.

use super::*;
use crate::parse::parse_flow_yaml_named;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixtures_dir(kind: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/convert_fixtures")
        .join(kind)
}

fn files_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut v: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| matches!(p.extension().and_then(|e| e.to_str()), Some("yml" | "yaml")))
        .collect();
    v.sort();
    v
}

/// Every workflow the repository carries as a legacy fixture: the `flows/`
/// directory at the repository root, plus the converter's own fixtures (which
/// hold the former .github/workflows/ci.yml as `github_actions_ci.yml`).
fn all_fixtures() -> Vec<PathBuf> {
    let mut v = Vec::new();
    for d in [root().join("flows"), fixtures_dir("ok")] {
        v.extend(files_in(&d));
    }
    v
}

#[test]
fn every_workflow_fixture_converts_with_proven_equivalence() {
    let fixtures = all_fixtures();
    assert!(
        fixtures.len() >= 6,
        "the sweep must not pass by finding nothing: {fixtures:?}"
    );
    for f in fixtures {
        let name = f.display().to_string();
        let legacy = std::fs::read_to_string(&f).unwrap();
        let c = convert_workflow(&legacy, &name).unwrap_or_else(|e| panic!("{e}"));
        // Re-prove with the real parsers, independent of the converter's own call.
        let old = parse_flow_yaml_named(&legacy, &name).unwrap();
        let new = parse_flow_yaml_named(&c.converted, &name).unwrap();
        check_equivalence(&old, &new, c.mode).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(new.format_version, Some(1), "{name}");
        assert_eq!(
            old.format_version, None,
            "{name}: legacy parse must not change"
        );
        assert_eq!(c.steps, old.steps.len(), "{name}");
        assert!(c.diff.contains("+format_version: 1"), "{name}:\n{}", c.diff);
        assert_eq!(
            c.converted.lines().count(),
            legacy.lines().count() + 2,
            "{name}: only the two envelope lines may be added"
        );
    }
}

#[test]
fn scheduled_flows_get_scheduled_mode_and_others_routed() {
    let mode = |n: &str| {
        let t = std::fs::read_to_string(fixtures_dir("ok").join(n)).unwrap();
        convert_workflow(&t, n).unwrap().mode
    };
    assert_eq!(mode("scheduled.yml"), FlowMode::Scheduled);
    assert_eq!(mode("routed.yml"), FlowMode::Routed);
    assert_eq!(mode("matrix_run.yml"), FlowMode::Routed);
}

#[test]
fn matrix_values_are_bound_as_env_yet_mean_the_same_command() {
    let t = std::fs::read_to_string(fixtures_dir("ok").join("matrix_run.yml")).unwrap();
    let c = convert_workflow(&t, "m").unwrap();
    let new = parse_flow_yaml_named(&c.converted, "m").unwrap();
    let old = parse_flow_yaml_named(&t, "m").unwrap();
    // The typed grammar really did bind: the commands differ as text.
    assert!(
        new.steps[0].run[0].contains("\"${FORGE_EXPR_0}\""),
        "{:?}",
        new.steps[0].run
    );
    assert_eq!(
        old.steps[0].run[0],
        "cargo +stable test --target x86_64-unknown-linux-gnu"
    );
    assert!(new.steps[0].env.contains_key("FORGE_EXPR_0"));
}

#[test]
fn every_refusal_fixture_is_refused_by_name() {
    let dir = fixtures_dir("refuse");
    let want = [
        ("single_quote.yml", "single quotes"),
        ("unsafe_value.yml", "a b"),
        ("foreign_expression.yml", "github"),
        ("unspaced_expression.yml", "not equivalent"),
        ("reserved_name.yml", "FORGE_EXPR_"),
        ("already_versioned.yml", "already versioned"),
        ("not_a_flow.yml", "does not parse"),
        ("job_workflow.yml", "already a job workflow"),
        ("backslash.yml", "backslash"),
        ("heredoc.yml", "heredoc"),
    ];
    assert_eq!(
        files_in(&dir).len(),
        want.len(),
        "a refusal fixture has no expectation"
    );
    for (file, needle) in want {
        let t = std::fs::read_to_string(dir.join(file)).unwrap();
        let e = convert_workflow(&t, file).expect_err(file);
        assert!(e.starts_with(file) && e.contains("refused"), "{file}: {e}");
        assert!(e.contains(needle), "{file}: expected `{needle}` in: {e}");
    }
}

#[test]
fn converting_twice_is_refused_not_stacked() {
    let t = "name: n\nsteps:\n  - id: a\n    run: echo hi\n";
    let once = convert_workflow(t, "n").unwrap();
    let e = convert_workflow(&once.converted, "n").unwrap_err();
    assert!(e.contains("already versioned"), "{e}");
}

fn pair() -> (Flow, Flow) {
    let t = "name: n\nsteps:\n  - id: a\n    run: echo hi\n    env:\n      K: v\n    expect: json\n    cache:\n      - name: c\n        key: k\n        paths: [p]\n    branches:\n      - condition: .success == true\n        goto: b\n    default: b\n  - id: b\n    run: echo b\n";
    let c = convert_workflow(t, "n").unwrap();
    (
        parse_flow_yaml_named(t, "n").unwrap(),
        parse_flow_yaml_named(&c.converted, "n").unwrap(),
    )
}

type Mutation = Box<dyn Fn(&mut Flow)>;

#[test]
fn a_deliberately_non_equivalent_conversion_is_refused_with_the_first_difference() {
    let (old, new) = pair();
    check_equivalence(&old, &new, FlowMode::Routed).unwrap();
    let cases: Vec<(&str, Mutation, &str)> = vec![
        (
            "command",
            Box::new(|f| f.steps[0].run[0] = "echo bye".into()),
            "step 'a' field `run`",
        ),
        (
            "env",
            Box::new(|f| {
                f.steps[0].env.insert("K".into(), "w".into());
            }),
            "field `env`",
        ),
        (
            "extra env",
            Box::new(|f| {
                f.steps[0].env.insert("FORGE_EXPR_0".into(), "x".into());
            }),
            "field `env`",
        ),
        (
            "expect",
            Box::new(|f| f.steps[0].expect = crate::types::FlowExpect::Text),
            "field `expect`",
        ),
        (
            "branch",
            Box::new(|f| f.steps[0].branches[0].goto = "a".into()),
            "field `branches`",
        ),
        (
            "default",
            Box::new(|f| f.steps[0].default = None),
            "field `default`",
        ),
        (
            "cache",
            Box::new(|f| f.steps[0].cache[0].key = "z".into()),
            "field `cache`",
        ),
        (
            "step id",
            Box::new(|f| f.steps[1].id = "c".into()),
            "step ids",
        ),
        ("name", Box::new(|f| f.name = "other".into()), "flow name"),
        (
            "mode",
            Box::new(|f| f.mode = Some(FlowMode::Scheduled)),
            "envelope",
        ),
    ];
    for (what, mutate, needle) in cases {
        let mut bad = new.clone();
        mutate(&mut bad);
        let e = check_equivalence(&old, &bad, FlowMode::Routed).expect_err(what);
        assert!(e.contains(needle), "{what}: {e}");
    }
}

#[test]
fn legacy_that_changes_meaning_is_refused_end_to_end() {
    // The typed grammar renders `${{matrix.v}}` where the legacy replace leaves it literal.
    let t = "name: n\nsteps:\n  - id: a\n    run: echo\n    env:\n      A: ${{matrix.v}}\n    strategy:\n      matrix:\n        v: [x]\n";
    let e = convert_workflow(t, "n").unwrap_err();
    assert!(
        e.contains("not equivalent") && e.contains("field `env`"),
        "{e}"
    );
}

#[test]
fn the_envelope_goes_below_header_comments_and_after_a_document_marker() {
    let t = "# header\n\nname: n\nsteps:\n  - id: a\n    run: echo hi\n";
    let c = convert_workflow(t, "n").unwrap();
    assert!(
        c.converted
            .starts_with("# header\n\nformat_version: 1\nmode: routed\nname: n\n"),
        "{}",
        c.converted
    );
    let t = "---\nname: n\nsteps:\n  - id: a\n    run: echo hi\n";
    let c = convert_workflow(t, "n").unwrap();
    assert!(
        c.converted.starts_with("---\nformat_version: 1\n"),
        "{}",
        c.converted
    );
}

#[test]
fn unified_diff_shapes() {
    assert_eq!(unified_diff("a\nb\n", "a\nb\n", "f"), "");
    let d = unified_diff("a\nb\nc\n", "a\nX\nc\n", "f");
    assert!(d.contains("@@ -1,3 +1,3 @@\n a\n-b\n+X\n c\n"), "{d}");
    let d = unified_diff("a\n", "x\ny\na\n", "f");
    assert!(d.contains("@@ -1,1 +1,3 @@\n+x\n+y\n a\n"), "{d}");
}

#[test]
fn converting_touches_no_file() {
    let dir = fixtures_dir("ok");
    let snapshot = tree(&dir);
    for f in files_in(&dir) {
        let t = std::fs::read_to_string(&f).unwrap();
        convert_workflow(&t, "x").unwrap();
    }
    assert_eq!(snapshot, tree(&dir));
}

fn tree(dir: &Path) -> Vec<(PathBuf, u64)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            let m = e.metadata().unwrap();
            if m.is_dir() {
                stack.push(p.clone());
            }
            out.push((p, m.len()));
        }
    }
    out.sort();
    out
}
