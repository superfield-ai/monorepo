//! `ci-per-check-evidence-carry-forward`: the fingerprint, the reuse rule and
//! its preconditions, on fixtures with no git. The git side is
//! `forge_workflow`'s `tests/evidence_reuse.rs`.

use super::*;
use crate::plan::results::{StepAttempt, StepResultFile};
use crate::StepConclusion;

fn tree(files: &[(&str, &str)]) -> Vec<TreeEntry> {
    files
        .iter()
        .map(|(p, o)| TreeEntry {
            path: p.to_string(),
            oid: o.to_string(),
        })
        .collect()
}

/// `app` depends on `lib`; `other` stands alone; `blueprint/` is a lane.
fn closures() -> Closures {
    let mut packages = BTreeMap::new();
    for (name, dir, closure) in [
        ("app", "crates/app", vec!["app", "lib"]),
        ("lib", "crates/lib", vec!["lib"]),
        ("other", "crates/other", vec!["other"]),
    ] {
        packages.insert(
            name.to_string(),
            ClosureEntry {
                dir: dir.to_string(),
                closure: closure.into_iter().map(String::from).collect(),
            },
        );
    }
    Closures {
        packages,
        lanes: vec!["blueprint/".to_string()],
    }
}

const BASE: &[(&str, &str)] = &[
    ("Cargo.lock", "lock1"),
    ("Cargo.toml", "ws1"),
    ("ci/gates.sh", "gates1"),
    ("crates/app/src/lib.rs", "app1"),
    ("crates/lib/src/lib.rs", "lib1"),
    ("crates/other/src/lib.rs", "other1"),
    ("docs/guide.md", "guide1"),
    ("blueprint/rules/a.yaml", "bp1"),
];

fn with(changes: &[(&str, &str)]) -> Vec<TreeEntry> {
    let mut files: BTreeMap<&str, &str> = BASE.iter().copied().collect();
    for (p, o) in changes {
        files.insert(p, o);
    }
    tree(&files.into_iter().collect::<Vec<_>>())
}

fn wanted() -> BTreeSet<String> {
    ["app", "lib", "other"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

fn fp(t: &[TreeEntry], reads: &[ReadHit], env: &[&str]) -> InputFingerprints {
    let env: Vec<String> = env.iter().map(|s| s.to_string()).collect();
    let docs = vec!["**/*.md".to_string(), "docs/**".to_string()];
    let w = wanted();
    let cl = closures();
    fingerprint_tree(
        t,
        &FingerprintInputs {
            selector: "sel1",
            closures: &cl,
            docs: &docs,
            barriers: &[],
            reads,
            environment: &env,
            wanted: &w,
        },
    )
}

#[test]
fn a_change_reaches_only_the_fingerprints_of_the_checks_whose_closure_holds_it() {
    let a = fp(&with(&[]), &[], &["forgectl 1"]);
    let b = fp(
        &with(&[("crates/lib/src/lib.rs", "lib2")]),
        &[],
        &["forgectl 1"],
    );
    assert_eq!(a.global_inputs, b.global_inputs);
    assert_ne!(a.check("lib").unwrap(), b.check("lib").unwrap());
    assert_ne!(
        a.check("app").unwrap(),
        b.check("app").unwrap(),
        "app depends on lib"
    );
    assert_eq!(a.check("other").unwrap(), b.check("other").unwrap());
    // A document no package owns, and a lane file, reach no fingerprint.
    let c = fp(
        &with(&[
            ("docs/guide.md", "guide2"),
            ("blueprint/rules/a.yaml", "bp2"),
        ]),
        &[],
        &["forgectl 1"],
    );
    assert_eq!(a, c);
    // The same tree gives the same fingerprints, in any order.
    let mut shuffled = with(&[]);
    shuffled.reverse();
    assert_eq!(a, fp(&shuffled, &[], &["forgectl 1"]));
}

#[test]
fn a_global_input_or_the_environment_changes_every_fingerprint() {
    let a = fp(&with(&[]), &[], &["forgectl 1"]);
    for change in [
        ("Cargo.lock", "lock2"),
        ("ci/gates.sh", "gates2"),
        ("tests/root.rs", "new"),
    ] {
        let b = fp(&with(&[change]), &[], &["forgectl 1"]);
        assert_ne!(a.global_inputs, b.global_inputs, "{change:?}");
        assert_ne!(a.check("other").unwrap(), b.check("other").unwrap());
    }
    let e = fp(&with(&[]), &[], &["forgectl 2"]);
    assert_ne!(a.environment, e.environment);
    assert_ne!(a.check("other").unwrap(), e.check("other").unwrap());
    // A Cargo.lock inside a package is global too, as the selector treats it.
    let nested = fp(
        &with(&[("crates/other/Cargo.lock", "x")]),
        &[],
        &["forgectl 1"],
    );
    assert_ne!(a.global_inputs, nested.global_inputs);
}

#[test]
fn a_trunk_pinned_barrier_makes_a_package_file_global() {
    let docs: Vec<String> = Vec::new();
    let barriers = vec!["crates/other/build.rs".to_string()];
    let w = wanted();
    let cl = closures();
    let run = |t: &[TreeEntry]| {
        fingerprint_tree(
            t,
            &FingerprintInputs {
                selector: "s",
                closures: &cl,
                docs: &docs,
                barriers: &barriers,
                reads: &[],
                environment: &[],
                wanted: &w,
            },
        )
    };
    let a = run(&with(&[("crates/other/build.rs", "b1")]));
    let b = run(&with(&[("crates/other/build.rs", "b2")]));
    assert_ne!(a.global_inputs, b.global_inputs);
    assert_ne!(a.check("app").unwrap(), b.check("app").unwrap());
}

#[test]
fn an_embedded_file_outside_the_closure_is_a_read_input() {
    // Built at run time, so this file is not itself a document reader to
    // `scripts/ci-gates.sh docs`.
    let line = format!(
        "const G: &str = include_str!({:?});",
        "../../../docs/guide.md"
    );
    let reads = scan_read_line("crates/other/src/lib.rs", 3, &line);
    assert_eq!(
        reads,
        vec![ReadHit::Embeds {
            file: "crates/other/src/lib.rs".into(),
            target: "../../../docs/guide.md".into()
        }]
    );
    let a = fp(&with(&[]), &reads, &[]);
    let b = fp(&with(&[("docs/guide.md", "guide2")]), &reads, &[]);
    assert_eq!(a.global_inputs, b.global_inputs, "a document is not global");
    assert_ne!(a.check("other").unwrap(), b.check("other").unwrap());
    assert_eq!(a.check("lib").unwrap(), b.check("lib").unwrap());
    assert_ne!(
        a.packages["other"].read_inputs, b.packages["other"].read_inputs,
        "the read inputs, not the closure, carry it"
    );
    assert_eq!(
        a.packages["other"].dependency_closure,
        b.packages["other"].dependency_closure
    );
}

#[test]
fn an_unplaceable_read_makes_the_fingerprint_unknown_for_every_package_that_holds_it() {
    for (line, why) in [
        (r#"let p = root.join("../fixtures/x");"#, "parent path"),
        (
            r#"include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/x"))"#,
            "include macro",
        ),
        (
            r#"Path::new((&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())).parent().unwrap()"#,
            "CARGO_MANIFEST_DIR",
        ),
        (r#"git(&["rev-parse", "--show-toplevel"])"#, "top level"),
        (r#"include_str!("missing.txt")"#, "not a file of the tree"),
    ] {
        let reads = scan_read_line("crates/lib/src/lib.rs", 7, line);
        let f = fp(&with(&[]), &reads, &[]);
        let err = f.check("lib").unwrap_err();
        assert!(err.contains(why), "{line}: {err}");
        assert!(f.check("app").is_err(), "app's closure holds lib");
        assert!(f.check("other").is_ok());
    }
    // A plain line reads nothing.
    assert!(scan_read_line("a.rs", 1, "let x = 1; // plain").is_empty());
}

#[test]
fn a_package_outside_trunks_graph_has_no_fingerprint() {
    let f = fp(&with(&[]), &[], &[]);
    assert!(f.check("unknown").is_err());
    let all = InputFingerprints::unknown_everywhere("trunk has no selector");
    assert_eq!(all.check("app").unwrap_err(), "trunk has no selector");
}

fn outcome(package: &str, binary: &str, passed: u32, failed: u32) -> CheckOutcome {
    CheckOutcome {
        package: package.into(),
        test_binary: binary.into(),
        passed,
        failed,
        ignored: 0,
    }
}

fn green(sha: &str, checks: Vec<CheckOutcome>) -> StepResultFile {
    StepResultFile {
        format_version: 1,
        sha: sha.into(),
        workflow: "ci".into(),
        workflow_hash: "h".into(),
        image: "i".into(),
        step: "ci".into(),
        conclusion: StepConclusion::Success,
        tests_collected: 3,
        tests_executed: 3,
        tests_skipped: 0,
        recorded_at: 1_000,
        receipt: None,
        selection: Vec::new(),
        profile: None,
        job_evidence: None,
        sandbox: None,
        prefetch: None,
        package_selection: None,
        trace_id: None,
        speculative_tree: None,
        speculative_entries: Vec::new(),
        per_check: checks,
        infrastructure_class: None,
        attempts: Vec::new(),
    }
}

fn record_of(sha: &str, fingerprints: InputFingerprints) -> ReuseRecord {
    ReuseRecord {
        mode: "shadow".into(),
        requested: ReuseMode::Shadow,
        gates: false,
        note: None,
        sha: sha.into(),
        run_id: Some("run-c".into()),
        recorded_at: 1_000,
        queued: false,
        fingerprints,
        source_sha: None,
        source_run: None,
        precondition: Some("no-source: x".into()),
        compared: false,
        checks: Vec::new(),
        misses: Vec::new(),
    }
}

struct Fixture {
    result: StepResultFile,
    record: ReuseRecord,
    target_checks: Vec<CheckOutcome>,
    target_fp: InputFingerprints,
    section: EvidenceReuseSection,
    disabled: BTreeMap<String, String>,
    audited: BTreeSet<String>,
    requested: ReuseMode,
    span: Result<(), String>,
}

impl Fixture {
    /// `C` is green with three checks; trunk then changed `crates/lib`.
    fn new() -> Self {
        let checks = vec![
            outcome("app", "app (src/lib.rs)", 2, 0),
            outcome("lib", "lib (src/lib.rs)", 2, 0),
            outcome("other", "other (src/lib.rs)", 2, 0),
        ];
        Fixture {
            result: green("c", checks.clone()),
            record: record_of("c", fp(&with(&[]), &[], &["env"])),
            target_checks: checks,
            target_fp: fp(&with(&[("crates/lib/src/lib.rs", "lib2")]), &[], &["env"]),
            section: EvidenceReuseSection {
                mode: ReuseMode::Shadow,
                ..Default::default()
            },
            disabled: BTreeMap::new(),
            audited: BTreeSet::new(),
            requested: ReuseMode::Shadow,
            span: Ok(()),
        }
    }

    fn run(&self) -> ReuseRecord {
        decide(
            Some(Source {
                sha: "c",
                result: Some(&self.result),
                record: Some(&self.record),
            }),
            Candidate {
                sha: "c2",
                run_id: Some("run-c2"),
                fingerprints: self.target_fp.clone(),
                profile: None,
                queued: false,
                per_check: &self.target_checks,
                decided: true,
                recorded_at: 2_000,
            },
            self.span.clone(),
            &Policy {
                requested: self.requested,
                section: &self.section,
                disabled: &self.disabled,
                audited: &self.audited,
            },
        )
    }
}

fn decision(r: &ReuseRecord, package: &str) -> (Decision, String) {
    let d = r.checks.iter().find(|c| c.package == package).unwrap();
    (d.decision, d.reason.clone())
}

#[test]
fn an_unchanged_fingerprint_is_reused_by_link_and_a_changed_one_reruns() {
    let r = Fixture::new().run();
    assert_eq!(r.precondition, None);
    assert_eq!(decision(&r, "other").0, Decision::Reuse);
    let link = r.checks.iter().find(|c| c.package == "other").unwrap();
    assert_eq!(
        link.fingerprint.as_deref(),
        Some(Fixture::new().target_fp.check("other").unwrap().as_str())
    );
    assert_eq!(r.source_sha.as_deref(), Some("c"));
    assert_eq!(r.source_run.as_deref(), Some("run-c"));
    assert_eq!(
        decision(&r, "lib"),
        (
            Decision::Rerun,
            "fingerprint changed: dependency closure".into()
        )
    );
    assert_eq!(decision(&r, "app").0, Decision::Rerun);
    assert!(r.compared && r.misses.is_empty() && !r.gates);
    let lines = r.lines();
    assert!(
        lines[0].starts_with("evidence reuse: shadow (requested shadow, gates nothing): would reuse 1 of 3 checks from the green at c (run run-c); 2 rerun; 0 miss(es)"),
        "{lines:?}"
    );
}

#[test]
fn a_check_that_did_not_pass_or_did_not_run_on_the_green_reruns() {
    let mut f = Fixture::new();
    f.result.per_check[2] = outcome("other", "other (src/lib.rs)", 0, 0);
    f.target_checks
        .push(outcome("other", "new (tests/new.rs)", 1, 0));
    let r = f.run();
    assert_eq!(
        r.checks
            .iter()
            .find(|c| c.check == "other/other (src/lib.rs)")
            .unwrap()
            .reason,
        "did not pass on the green"
    );
    assert_eq!(
        r.checks
            .iter()
            .find(|c| c.check == "other/new (tests/new.rs)")
            .unwrap()
            .reason,
        "did not run on the green"
    );
}

#[test]
fn an_unknown_fingerprint_reruns_its_check_only() {
    let mut f = Fixture::new();
    let reads = scan_read_line("crates/other/src/lib.rs", 1, r#"x.join("../y")"#);
    f.target_fp = fp(&with(&[]), &reads, &["env"]);
    let r = f.run();
    assert_eq!(r.precondition, None);
    let (d, why) = decision(&r, "other");
    assert_eq!(d, Decision::Rerun);
    assert!(why.starts_with("fingerprint unknown: "), "{why}");
    assert_eq!(decision(&r, "lib").0, Decision::Reuse);
}

#[test]
fn every_failed_precondition_reruns_the_full_set() {
    type Breaker = fn(&mut Fixture);
    let cases: Vec<(&str, Breaker)> = vec![
        ("span:", |f| f.span = Err("abc is not a clean merge".into())),
        ("source-not-green:", |f| {
            f.result.conclusion = StepConclusion::Failure
        }),
        ("source-infrastructure:", |f| {
            f.result.attempts.push(StepAttempt {
                attempt: 1,
                conclusion: StepConclusion::Interrupted,
                recorded_at: 1,
                infrastructure_class: Some("memory".into()),
                run_id: None,
            })
        }),
        ("source-no-per-check:", |f| f.result.per_check.clear()),
        ("unsupported-profile:", |f| {
            f.result.profile = Some("ctl".into())
        }),
        ("unsupported-profile:", |f| {
            f.result.speculative_tree = Some("t".into())
        }),
        ("source-unknown:", |f| {
            f.record.fingerprints = InputFingerprints::unknown_everywhere("no selector")
        }),
        ("selector-changed:", |f| {
            f.target_fp.selector = "sel2".into()
        }),
        ("global-changed:", |f| {
            f.target_fp = fp(&with(&[("Cargo.lock", "lock2")]), &[], &["env"])
        }),
        ("environment-changed:", |f| {
            f.target_fp = fp(&with(&[]), &[], &["env2"])
        }),
        ("candidate-unknown:", |f| {
            f.target_fp = InputFingerprints::unknown_everywhere("cargo metadata failed")
        }),
        ("too-old:", |f| f.section.max_age_hours = Some(0)),
    ];
    for (code, breaker) in cases {
        let mut f = Fixture::new();
        breaker(&mut f);
        let r = f.run();
        let why = r.precondition.clone().unwrap_or_default();
        assert!(why.starts_with(code), "{code}: {why}");
        assert!(
            r.checks.iter().all(|c| c.decision == Decision::Unknown),
            "{code}"
        );
        assert!(!r.compared && r.misses.is_empty());
        assert!(r.lines()[0].contains("full rerun ("), "{:?}", r.lines());
    }
}

#[test]
fn no_source_no_result_no_fingerprints_and_the_same_commit_are_preconditions() {
    let f = Fixture::new();
    let policy_section = f.section.clone();
    let empty = BTreeMap::new();
    let none = BTreeSet::new();
    let policy = Policy {
        requested: ReuseMode::Shadow,
        section: &policy_section,
        disabled: &empty,
        audited: &none,
    };
    let candidate = |sha: &'static str| Candidate {
        sha,
        run_id: None,
        fingerprints: f.target_fp.clone(),
        profile: None,
        queued: false,
        per_check: &f.target_checks,
        decided: true,
        recorded_at: 2_000,
    };
    let no_source = decide(None, candidate("c2"), Ok(()), &policy);
    assert!(no_source.precondition.unwrap().starts_with("no-source:"));
    let src = |result, record| Source {
        sha: "c",
        result,
        record,
    };
    let missing = decide(
        Some(src(None, Some(&f.record))),
        candidate("c2"),
        Ok(()),
        &policy,
    );
    assert!(missing.precondition.unwrap().starts_with("source-missing:"));
    let old = decide(
        Some(src(Some(&f.result), None)),
        candidate("c2"),
        Ok(()),
        &policy,
    );
    assert!(old
        .precondition
        .unwrap()
        .starts_with("source-no-fingerprints:"));
    let same = decide(
        Some(src(Some(&f.result), Some(&f.record))),
        candidate("c"),
        Ok(()),
        &policy,
    );
    assert!(same.precondition.unwrap().starts_with("same-commit:"));
    let mut queued = candidate("c2");
    queued.queued = true;
    let q = decide(
        Some(src(Some(&f.result), Some(&f.record))),
        queued,
        Ok(()),
        &policy,
    );
    assert!(q.queued && q.precondition.unwrap().starts_with("unsupported-profile:"));
}

#[test]
fn non_reusable_audited_and_disabled_checks_rerun() {
    let mut f = Fixture::new();
    f.section.non_reusable = vec!["other".into()];
    assert_eq!(
        decision(&f.run(), "other").1,
        "marked non-reusable on trunk"
    );
    let mut f = Fixture::new();
    f.section.non_reusable = vec!["other/oth*".into()];
    assert_eq!(decision(&f.run(), "other").0, Decision::Rerun);
    let mut f = Fixture::new();
    f.audited.insert("other/other (src/lib.rs)".into());
    assert_eq!(decision(&f.run(), "other").1, "under an open flake audit");
    let mut f = Fixture::new();
    f.disabled
        .insert("other".into(), "shadow miss on x at y".into());
    assert_eq!(
        decision(&f.run(), "other").1,
        "reuse disabled: shadow miss on x at y"
    );
}

#[test]
fn a_reused_check_that_fails_on_the_candidate_is_a_miss_that_disables_its_class() {
    let mut f = Fixture::new();
    f.target_checks[2] = outcome("other", "other (src/lib.rs)", 1, 1);
    let r = f.run();
    assert_eq!(r.misses.len(), 1);
    assert_eq!(r.misses[0].package, "other");
    assert!(r
        .lines()
        .iter()
        .any(|l| l == "evidence reuse miss: other/other (src/lib.rs) (reuse disabled for other)"));
    // A failing check the rule reran is not a miss.
    let mut f2 = Fixture::new();
    f2.target_checks[1] = outcome("lib", "lib (src/lib.rs)", 1, 1);
    assert!(f2.run().misses.is_empty());
    // The next decision reruns that class.
    let disabled = disabled_classes(std::slice::from_ref(&r));
    assert_eq!(
        disabled["other"],
        "shadow miss on other/other (src/lib.rs) at c2"
    );
    let mut f3 = Fixture::new();
    f3.disabled = disabled;
    assert_eq!(decision(&f3.run(), "other").0, Decision::Rerun);
    // A run that reached no verdict is not compared and records no miss.
    let mut f4 = Fixture::new();
    f4.target_checks[2] = outcome("other", "other (src/lib.rs)", 1, 1);
    let r4 = decide(
        Some(Source {
            sha: "c",
            result: Some(&f4.result),
            record: Some(&f4.record),
        }),
        Candidate {
            sha: "c2",
            run_id: None,
            fingerprints: f4.target_fp.clone(),
            profile: None,
            queued: false,
            per_check: &f4.target_checks,
            decided: false,
            recorded_at: 2_000,
        },
        Ok(()),
        &Policy {
            requested: ReuseMode::Shadow,
            section: &f4.section,
            disabled: &f4.disabled,
            audited: &f4.audited,
        },
    );
    assert!(!r4.compared && r4.misses.is_empty());
}

#[test]
fn enforce_is_recorded_as_requested_and_acts_as_shadow() {
    let mut f = Fixture::new();
    f.requested = ReuseMode::Enforce;
    let r = f.run();
    assert_eq!(r.mode, "shadow");
    assert_eq!(r.requested, ReuseMode::Enforce);
    assert!(!r.gates);
    assert_eq!(r.note.as_deref(), Some(ENFORCE_NOT_ACTIVATED));
    assert!(r.lines()[0].contains("(requested enforce, gates nothing)"));
}

#[test]
fn the_mode_parses_off_shadow_and_enforce_and_nothing_else() {
    for (text, mode) in [
        ("mode: off", ReuseMode::Off),
        ("mode: shadow", ReuseMode::Shadow),
        ("mode: enforce", ReuseMode::Enforce),
    ] {
        let s: EvidenceReuseSection = crate::plan::yaml::parse(text).unwrap();
        assert_eq!(s.mode, mode);
    }
    assert!(crate::plan::yaml::parse::<EvidenceReuseSection>("mode: on").is_err());
    assert!(!ReuseMode::Off.records());
    assert!(ReuseMode::Shadow.records() && ReuseMode::Enforce.records());
}

#[test]
fn a_record_round_trips_through_yaml() {
    let r = Fixture::new().run();
    let text = crate::plan::yaml::emit(&r).unwrap();
    let back: ReuseRecord = crate::plan::yaml::parse(&text).unwrap();
    assert_eq!(back, r);
}

#[test]
fn the_sample_report_measures_payoff_and_misses_and_never_activates() {
    let ok = Fixture::new().run();
    let mut later = ok.clone();
    later.recorded_at = ok.recorded_at + SAMPLE_SECONDS;
    let mut no_source = ok.clone();
    no_source.precondition = Some("global-changed: a global input changed".into());
    let report = sample_report(&[ok.clone(), later.clone(), no_source]);
    assert_eq!(report.comparisons, 2);
    assert_eq!(report.checks_required, 6);
    assert_eq!(report.checks_would_reuse, 2);
    assert_eq!(report.full_reruns["global-changed"], 1);
    assert!(report.meets_the_bar());
    assert!(report
        .lines()
        .last()
        .unwrap()
        .starts_with("enforce: not activated; the sample meets"));
    let mut f = Fixture::new();
    f.target_checks[2] = outcome("other", "other (src/lib.rs)", 1, 1);
    let missed = f.run();
    let report = sample_report(&[ok, later, missed]);
    assert_eq!(report.misses.len(), 1);
    assert!(!report.meets_the_bar());
    assert!(report
        .lines()
        .iter()
        .any(|l| l.starts_with("miss: other/other")));
}

#[test]
fn the_project_file_accepts_the_section_and_refuses_a_typo_in_it() {
    let ok = crate::config::ProjectConfig::parse(
        "ci:\n  command: x\n  evidence_reuse:\n    mode: shadow\n    non_reusable: [a]\n    barriers: ['rust-toolchain.toml']\n    max_age_hours: 72\n",
    )
    .unwrap();
    let section = ok.ci.evidence_reuse.unwrap();
    assert_eq!(section.mode, ReuseMode::Shadow);
    assert_eq!(section.max_age_hours, Some(72));
    let typo = crate::config::ProjectConfig::parse("ci:\n  evidence_reuse:\n    mdoe: shadow\n");
    assert!(typo.unwrap_err().contains("mdoe"));
    assert_eq!(
        crate::config::ProjectConfig::parse("ci:\n  command: x\n")
            .unwrap()
            .ci
            .evidence_reuse,
        None,
        "absent is off"
    );
}

/// `ci-flake-audit-and-recheck-log`: a check whose package has an open flake
/// audit in the plan store is never reused, whatever its fingerprint says.
/// Defeat run: the same fixture with the seam returning nothing reuses it.
#[test]
fn a_check_under_an_open_flake_audit_is_never_reused_and_an_empty_seam_reuses_it() {
    use crate::flake_audit::{self, OpenRequest, Opening, Outcome};
    let mut features = std::collections::HashMap::new();
    let mut repair = crate::types::Feature::archived_stub("repair", 0);
    repair.archived_at = None;
    repair.status = crate::model::FeatureStatus::InProgress;
    features.insert("repair".to_string(), repair);
    let audit = flake_audit::open(
        OpenRequest {
            id: "other-flake".to_string(),
            test: "other::tests::flaky".to_string(),
            package: "other".to_string(),
            repair_feature: "repair".to_string(),
            opening: Opening {
                candidate: None,
                candidate_sha: String::new(),
                outcomes: vec![Outcome::Pass, Outcome::Fail],
                trunk_sha: String::new(),
                trunk_outcome: Outcome::Pass,
            },
            expires: None,
        },
        &features,
        &std::collections::HashMap::new(),
        1_793_145_600,
    )
    .unwrap();
    let mut audits = std::collections::HashMap::new();
    audits.insert(audit.id.clone(), audit);

    // Defeat run first: with nothing audited the unchanged check is reused.
    let f = Fixture::new();
    assert_eq!(decision(&f.run(), "other").0, Decision::Reuse);

    let mut f = Fixture::new();
    f.audited = flake_audit::open_packages(&audits);
    assert_eq!(
        decision(&f.run(), "other"),
        (Decision::Rerun, "under an open flake audit".to_string())
    );
    assert_eq!(
        decision(&f.run(), "app"),
        decision(&Fixture::new().run(), "app"),
        "a package with no audit decides as it would without one"
    );

    // A closed audit no longer holds the check back.
    audits
        .get_mut("other-flake")
        .unwrap()
        .retire("gone", 1_793_145_600)
        .unwrap();
    let mut f = Fixture::new();
    f.audited = flake_audit::open_packages(&audits);
    assert_eq!(decision(&f.run(), "other").0, Decision::Reuse);
}
