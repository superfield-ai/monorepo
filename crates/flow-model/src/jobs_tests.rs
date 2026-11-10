use crate::jobs::*;
use crate::types::FlowStep;
use std::collections::BTreeMap;

pub(crate) fn step(id: &str, run: &str) -> FlowStep {
    FlowStep {
        id: id.into(),
        run: vec![run.into()],
        ..FlowStep::default()
    }
}

pub(crate) fn job(id: &str, needs: &[&str]) -> JobSpec {
    let mut j = JobSpec::new(id, vec![step("s", "true")]);
    j.needs = needs.iter().map(|s| s.to_string()).collect();
    j
}

fn wf(jobs: Vec<JobSpec>) -> JobWorkflow {
    JobWorkflow {
        name: "ci".into(),
        jobs,
    }
}

fn axes(v: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
    v.iter()
        .map(|(k, vs)| (k.to_string(), vs.iter().map(|s| s.to_string()).collect()))
        .collect()
}

#[test]
fn matrix_ids_are_stable_sorted_by_axis_and_ordered_by_value() {
    let mut j = job("test", &[]);
    j.matrix = axes(&[("rust", &["1.80", "stable"]), ("os", &["linux", "mac"])]);
    let g = wf(vec![j]).expand().unwrap();
    let ids: Vec<&str> = g.jobs.iter().map(|j| j.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "test[os=linux,rust=1.80]",
            "test[os=linux,rust=stable]",
            "test[os=mac,rust=1.80]",
            "test[os=mac,rust=stable]"
        ]
    );
}

#[test]
fn matrix_expansion_is_deterministic() {
    let mut j = job("t", &[]);
    j.matrix = axes(&[("a", &["1", "2", "3"]), ("b", &["x", "y"])]);
    let w = wf(vec![j]);
    assert_eq!(
        format!("{:?}", w.expand().unwrap()),
        format!("{:?}", w.expand().unwrap())
    );
}

#[test]
fn matrix_at_the_cap_is_allowed_and_over_it_names_the_cap() {
    let many = |n: usize| (0..n).map(|i| i.to_string()).collect::<Vec<_>>();
    let mut at = BTreeMap::new();
    at.insert("a".to_string(), many(16));
    at.insert("b".to_string(), many(16));
    assert_eq!(expand_matrix("j", &at).unwrap().len(), 256);

    let mut over = at.clone();
    over.insert("c".to_string(), many(2));
    let e = expand_matrix("j", &over).unwrap_err();
    assert!(e.contains("256"), "{e}");

    let mut huge = BTreeMap::new();
    for k in ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"] {
        huge.insert(k.to_string(), many(1000));
    }
    assert!(expand_matrix("j", &huge).unwrap_err().contains("256"));
}

#[test]
fn needs_on_a_matrix_job_means_every_variant() {
    let mut b = job("build", &[]);
    b.matrix = axes(&[("os", &["l", "m"])]);
    let g = wf(vec![b, job("pack", &["build"])]).expand().unwrap();
    assert_eq!(g.job("pack").unwrap().needs, ["build[os=l]", "build[os=m]"]);
}

#[test]
fn matrix_values_reach_steps_and_run_commands_stay_bound() {
    let mut j = job("t", &[]);
    j.steps = vec![step("s", "echo ${{ matrix.os }}")];
    j.matrix = axes(&[("os", &["a b"])]);
    let g = wf(vec![j]).expand().unwrap();
    let s = &g.jobs[0].steps[0];
    assert!(
        !s.run[0].contains("a b"),
        "value must not be spliced: {}",
        s.run[0]
    );
    assert!(s.env.values().any(|v| v == "a b"));
}

#[test]
fn graph_errors() {
    assert!(wf(vec![]).expand().is_err());
    assert!(wf(vec![job("a", &[]), job("a", &[])])
        .expand()
        .unwrap_err()
        .contains("duplicate"));
    assert!(wf(vec![job("a", &["zz"])])
        .expand()
        .unwrap_err()
        .contains("unknown"));
    assert!(wf(vec![job("a", &["a"])])
        .expand()
        .unwrap_err()
        .contains("itself"));
    assert!(wf(vec![job("a", &["b"]), job("b", &["a"])])
        .expand()
        .unwrap_err()
        .contains("cycle"));
    let mut empty = job("a", &[]);
    empty.steps.clear();
    assert!(wf(vec![empty]).expand().is_err());
    assert!(wf(vec![job("a[1]", &[])]).expand().is_err());
}

#[test]
fn inputs_must_come_from_a_needed_job_that_declares_the_output() {
    let mut p = job("p", &[]);
    p.outputs = vec!["bin".into()];
    let mut c = job("c", &["p"]);
    c.inputs = vec![ArtifactInput {
        name: "bin".into(),
        from: "p".into(),
    }];
    assert!(wf(vec![p.clone(), c.clone()]).expand().is_ok());

    let mut not_needed = c.clone();
    not_needed.needs.clear();
    assert!(wf(vec![p.clone(), not_needed])
        .expand()
        .unwrap_err()
        .contains("does not need"));

    let mut undeclared = c.clone();
    undeclared.inputs[0].name = "other".into();
    assert!(wf(vec![p.clone(), undeclared])
        .expand()
        .unwrap_err()
        .contains("does not declare"));

    let mut cleanup = c;
    cleanup.cleanup = true;
    assert!(wf(vec![p, cleanup])
        .expand()
        .unwrap_err()
        .contains("cleanup"));
}

#[test]
fn digest_shape() {
    assert!(is_valid_digest(&format!("sha256:{}", "a".repeat(64))));
    assert!(!is_valid_digest(&format!("sha256:{}", "A".repeat(64))));
    assert!(!is_valid_digest("sha256:abc"));
    assert!(!is_valid_digest(&"a".repeat(64)));
}
