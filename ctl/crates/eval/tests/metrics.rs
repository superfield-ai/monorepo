use forge_eval::{extract, Attempt, Distribution, Measured, Outcome, RawRecord, RunObservation};

fn att(fp: Option<&str>, progressed: Option<bool>, secs: Option<u64>) -> Attempt {
    Attempt {
        work_fingerprint: fp.map(Into::into),
        progressed,
        secs,
    }
}

fn rec(o: RunObservation) -> RawRecord {
    RawRecord::new("a", "t", 1, o)
}

fn full() -> RunObservation {
    let mut o = RunObservation::unmeasured(Outcome::Merged);
    o.coordination_calls = Some(12);
    o.tokens = Some(5000);
    o.cost_micro_usd = Some(15000);
    o.attempts = Some(vec![
        att(Some("x"), Some(true), Some(100)),
        att(Some("x"), Some(false), Some(40)),
        att(Some("y"), Some(false), Some(20)),
        att(Some("x"), Some(true), Some(5)),
    ]);
    o.started_at_secs = Some(1000);
    o.merged_at_secs = Some(1700);
    o.parked_causes = Some(vec!["spin".into(), "busy".into()]);
    o.correct = Some(true);
    o
}

#[test]
fn each_metric_is_computed_from_a_recorded_record() {
    let m = extract(&rec(full()));
    assert_eq!(m.coordination_calls, Measured::Known(12));
    assert_eq!(m.tokens, Measured::Known(5000));
    assert_eq!(m.cost_micro_usd, Measured::Known(15000));
    // x appears three times: two duplicates. y once.
    assert_eq!(m.duplicate_work, Measured::Known(2));
    // spin is the non-progressing attempts: 40 + 20.
    assert_eq!(m.spin_secs, Measured::Known(60));
    assert_eq!(m.time_to_merge_secs, Measured::Known(700));
    assert_eq!(
        m.parked_causes,
        Measured::Known(vec!["busy".to_string(), "spin".to_string()])
    );
    assert_eq!(m.correct, Measured::Known(true));
}

#[test]
fn a_missing_measurement_is_unknown_not_zero() {
    let m = extract(&rec(RunObservation::unmeasured(Outcome::Merged)));
    assert_eq!(m.coordination_calls, Measured::Unknown);
    assert_eq!(m.tokens, Measured::Unknown);
    assert_eq!(m.cost_micro_usd, Measured::Unknown);
    assert_eq!(m.duplicate_work, Measured::Unknown);
    assert_eq!(m.spin_secs, Measured::Unknown);
    assert_eq!(m.time_to_merge_secs, Measured::Unknown);
    assert_eq!(m.parked_causes, Measured::Unknown);
    assert_eq!(m.correct, Measured::Unknown);
}

#[test]
fn a_measured_zero_stays_known_zero() {
    let mut o = RunObservation::unmeasured(Outcome::Merged);
    o.attempts = Some(vec![]);
    o.parked_causes = Some(vec![]);
    o.coordination_calls = Some(0);
    let m = extract(&rec(o));
    assert_eq!(m.duplicate_work, Measured::Known(0));
    assert_eq!(m.spin_secs, Measured::Known(0));
    assert_eq!(m.parked_causes, Measured::Known(vec![]));
    assert_eq!(m.coordination_calls, Measured::Known(0));
}

#[test]
fn partial_attempt_data_is_unknown_where_it_could_hide_a_value() {
    let mut o = full();
    o.attempts = Some(vec![
        att(None, Some(true), Some(1)),
        att(Some("x"), Some(true), Some(1)),
    ]);
    let m = extract(&rec(o));
    assert_eq!(m.duplicate_work, Measured::Unknown);
    assert_eq!(m.spin_secs, Measured::Known(0));
    let mut o = full();
    o.attempts = Some(vec![att(Some("x"), Some(false), None)]);
    assert_eq!(extract(&rec(o)).spin_secs, Measured::Unknown);
    let mut o = full();
    o.attempts = Some(vec![att(Some("x"), None, Some(3))]);
    assert_eq!(extract(&rec(o)).spin_secs, Measured::Unknown);
}

#[test]
fn time_to_merge_needs_a_merge_and_ordered_timestamps() {
    let mut o = full();
    o.outcome = Outcome::Failed;
    assert_eq!(extract(&rec(o)).time_to_merge_secs, Measured::Unknown);
    let mut o = full();
    o.merged_at_secs = None;
    assert_eq!(extract(&rec(o)).time_to_merge_secs, Measured::Unknown);
    let mut o = full();
    o.merged_at_secs = Some(10);
    assert_eq!(extract(&rec(o)).time_to_merge_secs, Measured::Unknown);
}

#[test]
fn distributions_use_known_values_and_count_unknown_apart() {
    let v = [
        Measured::Known(5),
        Measured::Unknown,
        Measured::Known(1),
        Measured::Known(9),
        Measured::Known(3),
        Measured::Unknown,
    ];
    let d = Distribution::of(&v);
    assert_eq!((d.count, d.unknown), (4, 2));
    assert_eq!(
        (d.min, d.median, d.p90, d.max),
        (Some(1), Some(3), Some(9), Some(9))
    );
    let none = Distribution::of(&[Measured::Unknown, Measured::Unknown]);
    assert_eq!(
        (none.count, none.unknown, none.min, none.median),
        (0, 2, None, None)
    );
}

#[test]
fn a_record_round_trips_with_nulls_for_unknown() {
    let r = rec(RunObservation::unmeasured(Outcome::Failed));
    let line = r.to_line();
    assert!(line.contains("\"tokens\":null"), "{line}");
    assert_eq!(serde_json::from_str::<RawRecord>(&line).unwrap(), r);
}
