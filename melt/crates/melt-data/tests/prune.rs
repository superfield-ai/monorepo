//! Usage signals and the pruning candidate report against real Postgres.

use melt_core::Redacted;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_data::prune::{
    apply, days_from_civil, declare_surface, parse_annotations, report, Annotation, Report,
    SurfaceKind, UsageRecorder,
};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};

const NOW: u64 = 1_800_000_000;
const DAY: u64 = 86_400;
const WINDOW: u32 = 90;

fn opts(pg: &Scope, user: &str, pw: &str, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: user.into(),
        password: Redacted::new(pw.into()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

struct Env {
    pg: Scope,
}

impl Env {
    fn new() -> Env {
        let pg = shared().scope();
        let roles = default_roles_for(&pg.suffix)
            .into_iter()
            .map(|r| (r, Redacted::new("pw".to_string())))
            .collect();
        run(&InitPlan {
            admin: opts(&pg, USER, &pg.password, DATABASE),
            roles,
        })
        .unwrap();
        let mut admin = Connection::connect(&opts(
            &pg,
            USER,
            &pg.password,
            &pg.name("superfield_analytics"),
        ))
        .unwrap();
        apply(&mut admin).unwrap();
        apply(&mut admin).expect("applying twice is a no-op");
        Env { pg }
    }

    fn admin(&self) -> Connection {
        Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_analytics"),
        ))
        .unwrap()
    }

    fn recorder(&self) -> UsageRecorder {
        UsageRecorder::new(Pool::new(
            opts(
                &self.pg,
                &self.pg.name("analytics_w"),
                "pw",
                &self.pg.name("superfield_analytics"),
            ),
            2,
        ))
    }

    fn reader(&self) -> Pool {
        Pool::new(
            opts(
                &self.pg,
                USER,
                &self.pg.password,
                &self.pg.name("superfield_analytics"),
            ),
            2,
        )
    }

    /// Declare surfaces long before the window opened.
    fn declare(&self, feature: &str, surfaces: &[(&str, SurfaceKind)]) {
        self.declare_at(feature, surfaces, NOW - 200 * DAY);
    }

    fn declare_at(&self, feature: &str, surfaces: &[(&str, SurfaceKind)], at: u64) {
        let mut a = self.admin();
        for (s, k) in surfaces {
            declare_surface(&mut a, feature, s, *k, at).unwrap();
        }
    }

    fn report(&self, notes: &[Annotation], shipped: &[&str], in_pipeline: &[&str]) -> Report {
        let shipped: Vec<String> = shipped.iter().map(|s| s.to_string()).collect();
        let pipe: Vec<String> = in_pipeline.iter().map(|s| s.to_string()).collect();
        report(&self.reader(), NOW, WINDOW, notes, &shipped, &pipe).unwrap()
    }
}

const TWO: [(&str, SurfaceKind); 2] = [
    ("button:export", SurfaceKind::Ui),
    ("GET /export", SurfaceKind::Api),
];

/// Both surfaces proved instrumented by a synthetic event, and never used for real.
fn instrumented_unused(env: &Env, feature: &str) {
    env.declare(feature, &TWO);
    let r = env.recorder();
    for (s, _) in TWO {
        r.record(feature, s, NOW - 150 * DAY, true).unwrap();
    }
}

fn names(v: &[melt_data::prune::Entry]) -> Vec<&str> {
    v.iter().map(|e| e.feature.as_str()).collect()
}

fn note(feature: &str, depends_on: &str, reviewed_days_ago: i64) -> Annotation {
    Annotation {
        feature: feature.into(),
        depends_on: depends_on.into(),
        reviewed_day: (NOW / DAY) as i64 - reviewed_days_ago,
        line: 1,
    }
}

#[test]
fn an_instrumented_feature_unused_everywhere_for_the_window_is_a_candidate() {
    let env = Env::new();
    instrumented_unused(&env, "export");
    let r = env.report(&[], &[], &[]);
    assert_eq!(names(&r.candidates), vec!["export"]);
    let e = &r.candidates[0];
    assert_eq!(e.surfaces.len(), 2);
    assert!(e
        .surfaces
        .iter()
        .all(|s| s.count == 0 && s.last_seen.is_none()));
    assert!(r.active.is_empty() && r.blocked.is_empty() && r.dormant.is_empty());
    assert_eq!((r.generated_at, r.lookback_days), (NOW, WINDOW));
}

#[test]
fn zero_day_window_never_proposes_a_candidate() {
    let env = Env::new();
    instrumented_unused(&env, "export");
    let r = report(&env.reader(), NOW, 0, &[], &[], &[]).unwrap();
    assert!(r.candidates.is_empty());
    assert_eq!(r.blocked[0].0, "export");
}

#[test]
fn backdated_declaration_cannot_hide_recent_first_instrumentation() {
    let env = Env::new();
    env.declare("export", &TWO);
    for (surface, _) in TWO {
        env.recorder()
            .record("export", surface, NOW - DAY, true)
            .unwrap();
    }
    let result = env.report(&[], &[], &[]);
    assert!(result.candidates.is_empty());
    assert_eq!(result.blocked[0].0, "export");
}

#[test]
fn real_use_on_any_one_surface_makes_the_feature_active() {
    let env = Env::new();
    instrumented_unused(&env, "export");
    env.recorder()
        .record("export", "GET /export", NOW - 10 * DAY, false)
        .unwrap();
    let r = env.report(&[], &[], &[]);
    assert_eq!(
        (r.active.clone(), r.candidates.len()),
        (vec!["export".to_string()], 0)
    );
}

#[test]
fn synthetic_events_prove_instrumentation_and_never_count_as_use() {
    let env = Env::new();
    instrumented_unused(&env, "export");
    // A synthetic event inside the window is still not use.
    env.recorder()
        .record("export", "button:export", NOW - 5 * DAY, true)
        .unwrap();
    let r = env.report(&[], &[], &[]);
    assert_eq!(names(&r.candidates), vec!["export"]);
    assert_eq!(r.candidates[0].surfaces[0].last_seen, None);
}

#[test]
fn the_window_edges_are_exact_and_old_use_is_reported_as_last_seen() {
    let env = Env::new();
    env.declare("edge", &TWO);
    let r = env.recorder();
    r.record("edge", "GET /export", NOW - 100 * DAY, false)
        .unwrap(); // long before the window
    r.record("edge", "button:export", NOW - 100 * DAY, true)
        .unwrap();
    let report = env.report(&[], &[], &[]);
    assert_eq!(names(&report.candidates), vec!["edge"]);
    let api = report.candidates[0]
        .surfaces
        .iter()
        .find(|s| s.surface == "GET /export")
        .unwrap();
    assert_eq!((api.count, api.last_seen), (0, Some(NOW - 100 * DAY)));

    let start = NOW - u64::from(WINDOW) * DAY;
    r.record("edge", "GET /export", start - 1, false).unwrap();
    assert!(
        env.report(&[], &[], &[]).active.is_empty(),
        "one second before the window is outside it"
    );
    r.record("edge", "GET /export", start, false).unwrap();
    assert_eq!(
        env.report(&[], &[], &[]).active,
        vec!["edge".to_string()],
        "the first second counts"
    );
}

#[test]
fn use_at_the_report_time_counts_and_use_after_it_does_not() {
    let env = Env::new();
    instrumented_unused(&env, "late");
    env.recorder()
        .record("late", "GET /export", NOW + 1, false)
        .unwrap();
    assert_eq!(
        names(&env.report(&[], &[], &[]).candidates),
        vec!["late"],
        "an event from the future is not use"
    );
    env.recorder()
        .record("late", "GET /export", NOW, false)
        .unwrap();
    assert_eq!(env.report(&[], &[], &[]).active, vec!["late".to_string()]);
}

#[test]
fn a_surface_that_never_emitted_blocks_the_verdict_and_is_named() {
    let env = Env::new();
    env.declare("silent", &TWO);
    env.recorder()
        .record("silent", "button:export", NOW - 150 * DAY, true)
        .unwrap();
    let r = env.report(&[], &[], &[]);
    assert!(r.candidates.is_empty());
    assert_eq!(r.blocked.len(), 1);
    assert!(
        r.blocked[0].1.contains("GET /export") && r.blocked[0].1.contains("not instrumented"),
        "{:?}",
        r.blocked
    );
}

#[test]
fn a_feature_in_use_is_active_even_when_one_of_its_surfaces_is_silent_or_new() {
    let env = Env::new();
    // Used for real on the UI surface. The API surface never emitted anything.
    env.declare("busy", &TWO);
    env.recorder()
        .record("busy", "button:export", NOW - DAY, false)
        .unwrap();
    // Used for real, with one surface declared inside the window.
    env.declare("fresh", &[("button:a", SurfaceKind::Ui)]);
    env.declare_at("fresh", &[("GET /a", SurfaceKind::Api)], NOW - 5 * DAY);
    env.recorder()
        .record("fresh", "button:a", NOW - DAY, false)
        .unwrap();
    let r = env.report(&[], &[], &[]);
    assert!(r.blocked.is_empty(), "{:?}", r.blocked);
    assert!(r.candidates.is_empty());
    assert_eq!(r.active, vec!["busy".to_string(), "fresh".to_string()]);
}

#[test]
fn one_kind_of_surface_is_not_enough_evidence() {
    let env = Env::new();
    env.declare(
        "thin",
        &[("GET /a", SurfaceKind::Api), ("GET /b", SurfaceKind::Api)],
    );
    for s in ["GET /a", "GET /b"] {
        env.recorder()
            .record("thin", s, NOW - 150 * DAY, true)
            .unwrap();
    }
    let r = env.report(&[], &[], &[]);
    assert!(r.candidates.is_empty());
    assert!(
        r.blocked[0].1.contains("two independent kinds"),
        "{:?}",
        r.blocked
    );
}

#[test]
fn a_surface_declared_inside_the_window_means_the_window_was_not_fully_observed() {
    let env = Env::new();
    let start = NOW - u64::from(WINDOW) * DAY;
    env.declare_at("fresh", &TWO[..1], start - 1);
    env.declare_at("fresh", &TWO[1..], start + 1);
    for (s, _) in TWO {
        env.recorder().record("fresh", s, NOW - DAY, true).unwrap();
    }
    let r = env.report(&[], &[], &[]);
    assert!(r.candidates.is_empty());
    assert!(
        r.blocked[0].1.contains("lookback window"),
        "{:?}",
        r.blocked
    );
    // Declared and first observed exactly at the window start is fully observed.
    env.declare_at("exact", &TWO, start);
    for (s, _) in TWO {
        env.recorder().record("exact", s, start, true).unwrap();
    }
    assert_eq!(names(&env.report(&[], &[], &[]).candidates), vec!["exact"]);
}

#[test]
fn a_current_dormant_annotation_protects_a_feature_until_its_dependency_ships() {
    let env = Env::new();
    instrumented_unused(&env, "export");
    let current = [note("export", "billing-v2", 10)];
    let r = env.report(&current, &[], &[]);
    assert_eq!(names(&r.dormant), vec!["export"]);
    assert!(r.candidates.is_empty());
    // Once the dependency has shipped the protection ends.
    let r = env.report(&current, &["billing-v2"], &[]);
    assert_eq!(names(&r.candidates), vec!["export"]);
    // A note about a different feature protects nothing.
    let r = env.report(&[note("other", "x", 1)], &[], &[]);
    assert_eq!(names(&r.candidates), vec!["export"]);
}

#[test]
fn a_current_annotation_wins_regardless_of_scan_order() {
    let env = Env::new();
    instrumented_unused(&env, "export");
    let stale = note("export", "old-dependency", 181);
    let current = note("export", "new-dependency", 1);
    for notes in [
        [stale.clone(), current.clone()],
        [current.clone(), stale.clone()],
    ] {
        let result = env.report(&notes, &[], &[]);
        assert_eq!(names(&result.dormant), vec!["export"]);
        assert!(result.blocked.is_empty());
    }
}

#[test]
fn a_stale_or_future_dated_annotation_blocks_instead_of_protecting_or_pruning() {
    let env = Env::new();
    instrumented_unused(&env, "export");
    let ok = env.report(&[note("export", "b", 180)], &[], &[]);
    assert_eq!(
        names(&ok.dormant),
        vec!["export"],
        "reviewed exactly 180 days ago is current"
    );
    for (label, n) in [
        ("stale", note("export", "b", 181)),
        ("future", note("export", "b", -1)),
    ] {
        let r = env.report(&[n], &[], &[]);
        assert!(r.candidates.is_empty() && r.dormant.is_empty(), "{label}");
        assert!(
            r.blocked[0].1.contains("annotation"),
            "{label}: {:?}",
            r.blocked
        );
    }
}

#[test]
fn features_already_in_the_pipeline_are_not_proposed_again() {
    let env = Env::new();
    instrumented_unused(&env, "export");
    let r = env.report(&[], &[], &["export"]);
    assert_eq!(
        (r.in_pipeline, r.candidates.len()),
        (vec!["export".to_string()], 0)
    );
}

#[test]
fn a_scanned_annotation_flows_into_the_report() {
    let env = Env::new();
    instrumented_unused(&env, "export");
    let day = |d: &str| {
        let p: Vec<i64> = d.split('-').map(|x| x.parse().unwrap()).collect();
        days_from_civil(p[0], p[1], p[2]).unwrap()
    };
    let reviewed = (NOW / DAY) as i64 - 20;
    let (y, m, d) = civil(reviewed);
    let src = format!("// DORMANT_BY_DESIGN feature=export depends_on=billing-v2 reviewed_at={y:04}-{m:02}-{d:02}\n");
    let notes = parse_annotations(&src).unwrap();
    assert_eq!(notes[0].reviewed_day, day(&format!("{y:04}-{m:02}-{d:02}")));
    assert_eq!(names(&env.report(&notes, &[], &[]).dormant), vec!["export"]);
}

/// The calendar date of a day number, for building test sources.
fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

#[test]
fn undeclared_surfaces_are_refused_and_the_recorder_can_only_insert() {
    let env = Env::new();
    instrumented_unused(&env, "export");
    let rec = env.recorder();
    assert!(
        rec.record("export", "GET /nowhere", NOW, false).is_err(),
        "an undeclared surface cannot record"
    );
    assert!(rec.record("ghost", "x", NOW, false).is_err());
    let mut a = Connection::connect(&opts(
        &env.pg,
        &env.pg.name("analytics_w"),
        "pw",
        &env.pg.name("superfield_analytics"),
    ))
    .unwrap();
    for sql in [
        "select * from usage_events",
        "update usage_events set synthetic = false",
        "delete from usage_events",
        "insert into usage_surfaces (feature, surface, surface_type, declared_at) values ('sneak', 's', 'ui', 1)",
    ] {
        assert_eq!(a.query(sql, &[]).err().unwrap().sqlstate(), Some("42501"), "{sql}");
    }
}

#[test]
fn events_hold_no_person() {
    let env = Env::new();
    let cols: Vec<String> = env
        .admin()
        .query("select column_name from information_schema.columns where table_name = 'usage_events' order by ordinal_position", &[])
        .unwrap()
        .rows
        .into_iter()
        .filter_map(|r| r[0].clone())
        .collect();
    assert_eq!(cols, ["id", "feature", "surface", "at", "synthetic"]);
}

#[test]
fn bad_feature_and_surface_names_are_refused() {
    let env = Env::new();
    let mut a = env.admin();
    for (f, s) in [
        ("Bad", "x"),
        ("", "x"),
        ("ok", ""),
        ("ok", " lead"),
        ("ok", "trail "),
        ("ok", "a  b"),
        ("ok", "x;y"),
        ("ok", "a\nb"),
    ] {
        assert!(
            declare_surface(&mut a, f, s, SurfaceKind::Ui, 1).is_err(),
            "{f} / {s}"
        );
    }
    assert!(declare_surface(&mut a, "ok", "GET /a/{id}/b:c-d_e.f", SurfaceKind::Ui, 1).is_ok());
    assert!(
        declare_surface(&mut a, "ok", "GET /a/{id}/b:c-d_e.f", SurfaceKind::Ui, 1).is_err(),
        "declared twice"
    );
}
