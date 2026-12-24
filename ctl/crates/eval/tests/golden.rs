//! Golden report test. Two arms, ten fake runs each, produce a byte-identical
//! report and raw-data copy on every run. Set `EVAL_BLESS=1` to rewrite the
//! golden files after an intended change, then review the diff.

mod common;
use forge_eval::runner::read_results;
use forge_eval::{report, run_all, FakeExecutor, RunOptions};
use std::path::{Path, PathBuf};

fn golden(name: &str) -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("tests/golden")
        .join(name)
}

fn produce(tag: &str) -> (String, String) {
    let m = common::manifest();
    let dir = common::scratch(tag);
    let results = dir.join("results.jsonl");
    run_all(&m, &FakeExecutor::new(), &results, &RunOptions::default()).unwrap();
    let recs = read_results(&results, false).unwrap();
    let out = dir.join("out");
    report::write_report(&m, &recs, &out).unwrap();
    (
        std::fs::read_to_string(out.join("report.md")).unwrap(),
        std::fs::read_to_string(out.join("raw.jsonl")).unwrap(),
    )
}

#[test]
fn the_report_and_raw_copy_match_the_golden_files_byte_for_byte() {
    let (md, raw) = produce("golden-a");
    if std::env::var_os("EVAL_BLESS").is_some() {
        std::fs::write(golden("report.md"), &md).unwrap();
        std::fs::write(golden("raw.jsonl"), &raw).unwrap();
    }
    assert_eq!(
        md,
        std::fs::read_to_string(golden("report.md")).unwrap(),
        "report.md drifted"
    );
    assert_eq!(
        raw,
        std::fs::read_to_string(golden("raw.jsonl")).unwrap(),
        "raw.jsonl drifted"
    );
}

#[test]
fn two_independent_runs_yield_identical_bytes() {
    assert_eq!(produce("golden-b"), produce("golden-c"));
}

#[test]
fn record_order_in_the_input_does_not_change_the_output() {
    let m = common::manifest();
    let dir = common::scratch("golden-order");
    let results = dir.join("results.jsonl");
    run_all(&m, &FakeExecutor::new(), &results, &RunOptions::default()).unwrap();
    let mut recs = read_results(&results, false).unwrap();
    let a = (report::render(&m, &recs).unwrap(), report::raw_copy(&recs));
    recs.reverse();
    assert_eq!(
        a,
        (report::render(&m, &recs).unwrap(), report::raw_copy(&recs))
    );
}

#[test]
fn the_report_shows_unknown_and_never_a_zero_for_unmeasured_values() {
    let m = common::manifest();
    let mut recs: Vec<_> = m
        .plan()
        .iter()
        .map(|(a, t, r)| {
            forge_eval::RawRecord::new(
                a,
                t,
                *r,
                forge_eval::RunObservation::unmeasured(forge_eval::Outcome::Failed),
            )
        })
        .collect();
    let md = report::render(&m, &recs).unwrap();
    assert!(
        md.contains("| tokens | 0 | 10 | unknown | unknown | unknown | unknown |"),
        "{md}"
    );
    assert!(md.contains("- cost: unknown"), "{md}");
    assert!(
        md.contains("- correct: 0 of 0 verified, 10 unknown"),
        "{md}"
    );
    // A repeated key is refused rather than double counted.
    recs.push(recs[0].clone());
    assert!(report::render(&m, &recs).is_err());
}
