//! The runtime conformance suite (`fastenv::conformance`) run against the
//! journal-backed fixture, its self-validation, and its defeat runs.
//!
//! This is developer-host (advisory) evidence. The fixture is not a provider:
//! no process starts and nothing is isolated. The same suite runs against melt's
//! `LocalProvider` in `melt/crates/melt-runtime/tests/provider_conformance.rs`,
//! which the repository's CI runs. A case that cannot run here is reported
//! `skipped` or `not covered` in the report, never as a pass.

use std::path::PathBuf;

use fastenv::backend::Backend;
use fastenv::conformance::fixture::{FixtureDefeat, JournalFixture};
use fastenv::conformance::*;

fn run(f: &JournalFixture, profile: &str) -> Report {
    let r = run_profile(f, profile);
    eprintln!("{}", r.summary());
    if let Some(dir) = std::env::var_os("CONFORMANCE_REPORT_DIR") {
        r.write_to(&PathBuf::from(dir)).expect("write the report");
    }
    r
}

fn codes(r: &Report) -> Vec<OverclaimCode> {
    r.validate().into_iter().map(|o| o.code).collect()
}

fn failed(r: &Report) -> Vec<String> {
    match &r.verdict {
        Verdict::Failed { cases } => cases.clone(),
        other => panic!("expected a failed verdict, got {other:?}"),
    }
}

#[test]
fn the_fixture_passes_the_executable_contract_and_the_report_says_exactly_that() {
    let f = JournalFixture::new();
    let r = run(&f, CORE_PROFILE);
    assert_eq!(r.verdict, Verdict::Supported, "{}", r.summary());
    assert_eq!(r.validate(), vec![]);
    // Every case ran and none was refused, skipped or left uncovered.
    assert_eq!(r.counts.executed, r.counts.required);
    assert_eq!(
        r.counts.refused_unsupported + r.counts.skipped + r.counts.not_covered,
        0
    );
    assert!(
        r.counts.assertions > 100,
        "only {} assertions",
        r.counts.assertions
    );
    // The fixture proves nothing about isolation, and the report says so.
    assert!(r.claims.profile_supported);
    assert!(!r.claims.grant_proof);
    assert_eq!(r.subject.evidence, EvidenceTier::Fixture);
    assert_eq!(r.subject.tier_label, "fixture");
    assert!(!r.subject.protected);
    // The exact provider, version, host and kernel are recorded.
    assert_eq!(r.subject.provider, "journal-fixture");
    assert_eq!(r.subject.backend_version, 1);
    assert_ne!(r.subject.host.kernel, "unknown");
    assert!(!r.subject.host.arch.is_empty());
    assert_eq!(r.capabilities.as_ref().unwrap().provider, "journal-fixture");
    assert!(r
        .method
        .iter()
        .any(|m| m.contains("no operating system process is killed")));
    // A report survives its own JSON.
    let back: Report = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
    assert_eq!(back, r);
    assert_eq!(back.validate(), vec![]);
}

#[test]
fn every_required_area_of_the_scenario_table_is_in_the_catalog() {
    let areas: std::collections::BTreeSet<&str> = CATALOG.iter().map(|c| c.area).collect();
    for a in [
        "Authorization",
        "Image admission",
        "Lifecycle",
        "Retry",
        "Activation",
        "Recovery",
        "Identity",
        "Networking",
        "Storage",
        "Limits",
        "Events/logs",
        "Credentials",
        "Scheduling",
        "Effects",
        "Provider mapping",
    ] {
        assert!(areas.contains(a), "no case for {a}");
    }
    // Each gap row names a plan feature, and each id is unique.
    let mut ids = std::collections::BTreeSet::new();
    for c in CATALOG {
        assert!(ids.insert(c.id), "duplicate case {}", c.id);
        assert_eq!(c.run.is_none(), c.gap.is_some(), "{}", c.id);
        if let Some(g) = c.gap {
            assert!(!g.owner.is_empty() && !g.reason.is_empty(), "{}", c.id);
        }
        for p in c.profiles {
            assert!(PROFILES.contains(p), "{} names unknown profile {p}", c.id);
        }
    }
}

#[test]
fn a_profile_the_provider_does_not_list_is_unsupported_and_refusals_pass_separately() {
    let f = JournalFixture::new();
    for p in PROFILES.iter().filter(|p| **p != CORE_PROFILE) {
        let r = run(&f, p);
        match &r.verdict {
            Verdict::Unsupported { missing } => {
                assert!(
                    missing.contains(&format!("profile:{p}")),
                    "{p}: {missing:?}"
                )
            }
            other => panic!("{p}: {other:?}"),
        }
        assert_eq!(r.validate(), vec![], "{p}");
        assert!(!r.claims.profile_supported && !r.claims.grant_proof, "{p}");
        // The refusal cases ran and passed on their own.
        let c = r.result("unproven-disk-bound-is-refused").unwrap();
        assert!(
            matches!(c.outcome, Outcome::RefusalVerified { assertions } if assertions > 0),
            "{p}"
        );
        // The positive cases are reported refused, never executed.
        let c = r
            .result("retry-identity-duplicate-returns-recorded-state")
            .unwrap();
        assert!(
            matches!(&c.outcome, Outcome::RefusedUnsupported { missing } if missing == &format!("profile:{p}")),
            "{p}"
        );
        assert_eq!(
            r.counts.executed,
            r.results
                .iter()
                .filter(|c| c.kind == CaseKind::Refusal)
                .count()
                + usize::from(r.result("host-process-identity-is-pinned").is_some()),
            "{p}"
        );
    }
}

#[test]
fn a_provider_that_lists_a_deployment_profile_is_still_incomplete_until_every_required_case_runs() {
    let f = JournalFixture::new().advertising("native-worker");
    let r = run(&f, "native-worker");
    match &r.verdict {
        Verdict::Incomplete { open } => {
            for gap in [
                "grant-isolation",
                "networking-declared-paths-and-denials",
                "scheduling-fencing-reservations-and-drain",
            ] {
                assert!(open.iter().any(|o| o == gap), "{gap} is not open: {open:?}");
            }
        }
        other => panic!("{other:?}\n{}", r.summary()),
    }
    assert!(!r.claims.profile_supported && !r.claims.grant_proof);
    assert_eq!(r.validate(), vec![]);
    // The executable cases did run and hold.
    assert!(r.results.iter().filter(|c| c.outcome.executed()).count() >= 10);
    // Each gap names the plan feature that owns it.
    for c in &r.results {
        if let Outcome::NotCovered { owner, reason } = &c.outcome {
            assert!(!owner.is_empty() && !reason.is_empty(), "{}", c.id);
        }
    }
}

// ---- defeat runs of the suite itself ------------------------------------------

#[test]
fn defeat_run_a_provider_with_no_retry_identity_fails_the_retry_cases() {
    let f = JournalFixture::new().defeated(FixtureDefeat::IgnoreRetryIdentity);
    let r = run(&f, CORE_PROFILE);
    let bad = failed(&r);
    for id in [
        "retry-identity-duplicate-returns-recorded-state",
        "retry-lost-reply-repeats-no-effect",
        "retry-uncertain-exec-is-never-rerun",
        "recovery-death-at-every-durable-boundary",
    ] {
        assert!(bad.iter().any(|b| b == id), "{id} did not fail: {bad:?}");
    }
    assert!(!r.claims.profile_supported);
    assert_eq!(
        r.validate(),
        vec![],
        "an honest failing report is still valid"
    );
}

#[test]
fn defeat_run_a_provider_that_accepts_a_changed_body_fails_its_case() {
    let f = JournalFixture::new().defeated(FixtureDefeat::IgnoreChangedBody);
    let r = run(&f, CORE_PROFILE);
    assert!(
        failed(&r)
            .iter()
            .any(|b| b == "retry-identity-changed-body-is-refused"),
        "{}",
        r.summary()
    );
}

#[test]
fn defeat_run_labeling_a_peer_container_with_a_parent_name_cannot_satisfy_native_nested_acceptance()
{
    let f = JournalFixture::new().advertising("native-nested");
    let mut r = run(&f, "native-nested");
    // Honest run reports incomplete due to unproven recursive containment and native cases
    match &r.verdict {
        Verdict::Incomplete { open } => {
            assert!(
                open.iter()
                    .any(|o| o == "recursive-containment-and-non-escalation"),
                "recursive-containment-and-non-escalation should be open: {open:?}"
            );
        }
        other => panic!("expected Incomplete verdict, got {other:?}"),
    }
    assert!(!r.claims.profile_supported);

    // Defeat attempt 1: claim supported by labeling peer container as parent/child in method
    r.method
        .push("peer container labeled with parent name".into());
    r.verdict = Verdict::Supported;
    r.claims.profile_supported = true;
    for c in &mut r.results {
        if matches!(c.outcome, Outcome::NotCovered { .. }) {
            c.outcome = Outcome::Asserted { assertions: 1 };
        }
    }
    r.counts.executed = r.results.len();
    r.counts.not_covered = 0;
    let c = codes(&r);
    assert!(
        c.contains(&OverclaimCode::SiblingCountedAsNested),
        "expected SiblingCountedAsNested in {c:?}"
    );

    // Defeat attempt 2: tier or subject relabeled as sibling
    let mut r2 = run(&f, "native-nested");
    r2.subject.tier_label = "sibling".into();
    let c2 = codes(&r2);
    assert!(
        c2.contains(&OverclaimCode::SiblingCountedAsNested),
        "expected SiblingCountedAsNested in {c2:?}"
    );
}

#[test]
fn self_validation_rejects_a_report_with_the_retry_identity_case_removed() {
    let f = JournalFixture::new();
    let mut r = run(&f, CORE_PROFILE);
    r.results
        .retain(|c| c.id != "retry-identity-duplicate-returns-recorded-state");
    let c = codes(&r);
    assert!(c.contains(&OverclaimCode::CaseMissing), "{c:?}");
    // Counts and verdict were not recomputed by the editor either.
    assert!(c.contains(&OverclaimCode::CountMismatch), "{c:?}");
}

#[test]
fn self_validation_rejects_a_weaker_tier_relabeled_as_grant() {
    let f = JournalFixture::new();
    // A fixture labeled grant.
    let mut r = run(&f, CORE_PROFILE);
    r.subject.tier_label = "grant".into();
    assert!(codes(&r).contains(&OverclaimCode::TierRelabeled));
    // Docker evidence upgraded to grant evidence.
    let mut r = run(&f, CORE_PROFILE);
    r.subject.kind = ProviderKind::Docker;
    r.subject.evidence = EvidenceTier::Grant;
    r.subject.tier_label = "grant".into();
    assert!(codes(&r).contains(&OverclaimCode::TierRelabeled));
    // The rejected trusted tier as a subject.
    let mut r = run(&f, CORE_PROFILE);
    r.subject.tier_label = "trusted".into();
    assert!(codes(&r).contains(&OverclaimCode::TierRelabeled));
    // A pass with the fixture's evidence claimed as grant proof.
    let mut r = run(&f, CORE_PROFILE);
    r.claims.grant_proof = true;
    assert!(codes(&r).contains(&OverclaimCode::GrantProofUnearned));
    // Even a native provider on grant evidence needs a protected runner and a grant host.
    let mut r = run(&f, CORE_PROFILE);
    r.subject.kind = ProviderKind::Native;
    r.subject.evidence = EvidenceTier::Grant;
    r.subject.tier_label = "grant".into();
    r.claims.grant_proof = true;
    r.subject.protected = false;
    assert!(codes(&r).contains(&OverclaimCode::GrantProofUnearned));
    r.subject.protected = true;
    r.subject.host.host_grant = false;
    assert!(codes(&r).contains(&OverclaimCode::GrantProofUnearned));
    // When every condition holds, the claim stands.
    r.subject.host.host_grant = true;
    assert_eq!(r.validate(), vec![]);
}

#[test]
fn self_validation_rejects_a_refusal_counted_as_the_execution_of_a_required_feature() {
    let f = JournalFixture::new();
    let honest = run(&f, "native-service");
    assert!(matches!(honest.verdict, Verdict::Unsupported { .. }));

    // A refusal rewritten as a verified refusal on a positive case.
    let mut r = honest.clone();
    for c in &mut r.results {
        if c.kind == CaseKind::Positive && matches!(c.outcome, Outcome::RefusedUnsupported { .. }) {
            c.outcome = Outcome::RefusalVerified { assertions: 1 };
        }
    }
    assert!(codes(&r).contains(&OverclaimCode::RefusalCountedAsExecution));

    // A refusal rewritten as an assertion, with the counts and claim updated to match.
    let mut r = honest.clone();
    for c in &mut r.results {
        if matches!(c.outcome, Outcome::RefusedUnsupported { .. }) {
            c.outcome = Outcome::Asserted { assertions: 1 };
        }
    }
    r.counts.executed += r.counts.refused_unsupported;
    r.counts.assertions += r.counts.refused_unsupported as u32;
    r.counts.refused_unsupported = 0;
    r.claims.profile_supported = true;
    let c = codes(&r);
    assert!(c.contains(&OverclaimCode::SupportedWithoutProof), "{c:?}");
    assert!(c.contains(&OverclaimCode::VerdictMismatch), "{c:?}");

    // Counting the refused cases as executed without touching the results.
    let mut r = honest.clone();
    r.counts.executed = r.counts.required;
    assert!(codes(&r).contains(&OverclaimCode::CountMismatch));

    // A claim of support over an unsupported verdict.
    let mut r = honest.clone();
    r.claims.profile_supported = true;
    assert!(codes(&r).contains(&OverclaimCode::SupportedWithoutProof));
}

#[test]
fn self_validation_rejects_empty_assertions_and_silent_gaps() {
    let f = JournalFixture::new().advertising("native-worker");
    let honest = run(&f, "native-worker");
    assert_eq!(honest.validate(), vec![]);

    let mut r = honest.clone();
    let c = r.results.iter_mut().find(|c| c.outcome.executed()).unwrap();
    c.outcome = Outcome::Asserted { assertions: 0 };
    assert!(codes(&r).contains(&OverclaimCode::EmptyAssertion));

    let mut r = honest.clone();
    let c = r
        .results
        .iter_mut()
        .find(|c| matches!(c.outcome, Outcome::NotCovered { .. }))
        .unwrap();
    c.outcome = Outcome::NotCovered {
        reason: String::new(),
        owner: String::new(),
    };
    assert!(codes(&r).contains(&OverclaimCode::SilentGap));

    let mut r = honest.clone();
    r.results[0].outcome = Outcome::Skipped { reason: " ".into() };
    assert!(codes(&r).contains(&OverclaimCode::SilentGap));

    let mut r = honest.clone();
    r.profile = "native-gold".into();
    assert!(codes(&r).contains(&OverclaimCode::UnknownProfile));
}

// ---- skips ---------------------------------------------------------------------

struct NoProc<'a>(&'a JournalFixture);
impl Harness for NoProc<'_> {
    fn subject(&self) -> Subject {
        self.0.subject()
    }
    fn backend(&self) -> &dyn Backend {
        self.0.backend()
    }
    fn faults(&self) -> Option<&dyn FaultControl> {
        self.0.faults()
    }
    fn proc_root(&self) -> PathBuf {
        PathBuf::from("/nonexistent-proc-root")
    }
}

#[test]
fn a_missing_host_prerequisite_is_a_named_skip_and_the_profile_is_not_supported() {
    let f = JournalFixture::new();
    let r = run_profile(&NoProc(&f), CORE_PROFILE);
    eprintln!("{}", r.summary());
    let skips = r.skips();
    assert_eq!(skips.len(), 1, "{}", r.summary());
    assert_eq!(skips[0].0, "host-process-identity-is-pinned");
    assert!(skips[0].1.contains("/nonexistent-proc-root"));
    // A skip never reads as a pass.
    assert!(
        matches!(&r.verdict, Verdict::Incomplete { open } if open == &["host-process-identity-is-pinned"])
    );
    assert!(!r.claims.profile_supported);
    assert_eq!(r.counts.skipped, 1);
    assert_eq!(r.counts.executed, r.counts.required - 1);
    assert_eq!(r.validate(), vec![]);
}

#[test]
fn a_skip_is_declared_only_with_its_name_and_a_reason() {
    let tsv = "# test\treason\nsuite::case_a\tno procfs\nsuite::case_b\t\n";
    assert!(skip_is_declared(tsv, "suite::case_a"));
    assert!(
        !skip_is_declared(tsv, "suite::case_b"),
        "a name with no reason is not a declaration"
    );
    assert!(!skip_is_declared(tsv, "suite::case_c"));
    assert!(!skip_is_declared(
        "# suite::case_a\tcommented out\n",
        "suite::case_a"
    ));
}

/// Runs only as the child of `a_skip_reaches_the_ci_skip_log_...`. Alone it does nothing.
#[test]
fn recorder_child() {
    if std::env::var_os("CONFORMANCE_SKIP_CHILD").is_none() {
        return;
    }
    let f = JournalFixture::new();
    run_profile(&NoProc(&f), CORE_PROFILE).record_skips("conformance");
}

#[test]
fn a_skip_reaches_the_ci_skip_log_and_the_gate_fails_unless_it_is_declared() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("skips.log");
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "recorder_child", "--test-threads=1"])
        .env("CONFORMANCE_SKIP_CHILD", "1")
        .env("FORGE_TEST_SKIP_LOG", &log)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = std::fs::read_to_string(&log).expect("the child recorded a skip");
    let line = text.lines().next().unwrap();
    let (name, reason) = line.split_once('\t').unwrap();
    assert!(
        name.starts_with("conformance::") && name.ends_with("recorder_child"),
        "{name}"
    );
    assert!(
        reason.contains("host-process-identity-is-pinned"),
        "{reason}"
    );

    // ci/skips.sh, the repository gate, reads that log.
    let gate = PathBuf::from(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../../ci/skips.sh");
    let run = |declared: &str| {
        let tsv = dir.path().join("declared.tsv");
        std::fs::write(&tsv, declared).unwrap();
        std::process::Command::new("sh")
            .arg(&gate)
            .env("FORGE_TEST_SKIP_LOG", &log)
            .env("FORGE_TEST_SKIPS_DECLARED", &tsv)
            .output()
            .unwrap()
    };
    let undeclared = run("# test\treason\n");
    assert!(
        !undeclared.status.success(),
        "an undeclared skip passed the gate"
    );
    assert!(String::from_utf8_lossy(&undeclared.stderr).contains(name));
    let declared = run(&format!("{name}\tthe test proc root is absent\n"));
    assert!(
        declared.status.success(),
        "{}",
        String::from_utf8_lossy(&declared.stderr)
    );
}
