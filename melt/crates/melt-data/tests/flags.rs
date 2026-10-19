//! Feature flags and the four-stage pruning pipeline against real Postgres.

use melt_core::Redacted;
use melt_data::flags::{apply, Approver, FlagError, Flags, RemovalBlock, SCOPE_WRITE};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const T0: u64 = 1_800_000_000;
const DAY: u64 = 86_400;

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
    clock: Arc<AtomicU64>,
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
        let mut admin =
            Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app")))
                .unwrap();
        apply(&mut admin).unwrap();
        apply(&mut admin).expect("applying twice is a no-op");
        Env {
            pg,
            clock: Arc::new(AtomicU64::new(T0)),
        }
    }

    fn flags(&self) -> Flags {
        let clock = self.clock.clone();
        Flags::new(Pool::new(
            opts(
                &self.pg,
                &self.pg.name("app_rw"),
                "pw",
                &self.pg.name("superfield_app"),
            ),
            6,
        ))
        .with_clock(move || clock.load(Ordering::SeqCst))
    }

    fn set_time(&self, t: u64) {
        self.clock.store(t, Ordering::SeqCst);
    }

    fn app(&self) -> Connection {
        Connection::connect(&opts(
            &self.pg,
            &self.pg.name("app_rw"),
            "pw",
            &self.pg.name("superfield_app"),
        ))
        .unwrap()
    }
}

fn person() -> Approver {
    Approver {
        id: "alice".into(),
        human: true,
        scopes: vec![SCOPE_WRITE.into()],
    }
}

/// Notice on day 0, disable on day 30, silence 30 days.
fn deprecate(env: &Env, name: &str) {
    env.flags()
        .create_deprecation(&person(), name, "team-a", T0, T0 + 30 * DAY, 30)
        .unwrap();
}

#[test]
fn a_flag_walks_the_four_stages_in_order_and_never_early() {
    let env = Env::new();
    let f = env.flags();
    deprecate(&env, "old-report");
    // Stage two: enabled behind a flag, with a notice.
    assert!(f.is_enabled("old-report").unwrap());
    let flag = f.get("old-report").unwrap().unwrap();
    assert_eq!(
        (flag.state.as_str(), flag.scheduled_disable_at),
        ("enabled", Some(T0 + 30 * DAY))
    );
    // Nothing happens before the date, and code removal is not yet possible.
    env.set_time(T0 + 30 * DAY - 1);
    assert_eq!(f.run_scheduled().unwrap(), Vec::<String>::new());
    assert!(f.is_enabled("old-report").unwrap());
    assert!(matches!(
        f.removal_check("old-report"),
        Err(FlagError::RemovalBlocked(RemovalBlock::NotDisabled))
    ));
    // Stage three: the schedule flips it, once.
    env.set_time(T0 + 30 * DAY);
    assert_eq!(f.run_scheduled().unwrap(), vec!["old-report".to_string()]);
    assert_eq!(
        f.run_scheduled().unwrap(),
        Vec::<String>::new(),
        "a second run flips nothing"
    );
    assert!(!f.is_enabled("old-report").unwrap());
    let flag = f.get("old-report").unwrap().unwrap();
    assert_eq!(flag.disabled_at, Some(T0 + 30 * DAY));
    assert_eq!(flag.removal_eligible_at, Some(T0 + 60 * DAY));
    // The silence period blocks stage four until its last second has passed.
    env.set_time(T0 + 60 * DAY - 1);
    assert!(matches!(
        f.removal_check("old-report"),
        Err(FlagError::RemovalBlocked(RemovalBlock::SilenceRunning))
    ));
    assert!(matches!(
        f.archive(&person(), "old-report"),
        Err(FlagError::RemovalBlocked(RemovalBlock::SilenceRunning))
    ));
    env.set_time(T0 + 60 * DAY);
    f.removal_check("old-report").unwrap();
    f.archive(&person(), "old-report").unwrap();
    // Archived, not deleted, and the history keeps every step.
    assert_eq!(f.get("old-report").unwrap().unwrap().state, "archived");
    assert!(!f.is_enabled("old-report").unwrap());
    assert_eq!(
        f.history("old-report").unwrap(),
        vec!["created:alice", "disabled:scheduler", "archived:alice"]
    );
}

#[test]
fn notice_and_silence_periods_are_at_least_thirty_days() {
    let env = Env::new();
    let f = env.flags();
    let p = person();
    assert!(matches!(
        f.create_deprecation(&p, "backdated", "o", T0 - 1, T0 + 30 * DAY, 30),
        Err(FlagError::Invalid(m)) if m.contains("past")
    ));
    // 29 days 23 h 59 m 59 s is too soon. Exactly 30 days is fine.
    let e = f
        .create_deprecation(&p, "soon", "o", T0, T0 + 30 * DAY - 1, 30)
        .unwrap_err();
    assert!(
        matches!(&e, FlagError::Invalid(m) if m.contains("30 days after")),
        "the code check, not only the table constraint, refuses: {e}"
    );
    assert!(f
        .create_deprecation(&p, "ok", "o", T0, T0 + 30 * DAY, 30)
        .is_ok());
    let e = f
        .create_deprecation(&p, "short-silence", "o", T0, T0 + 30 * DAY, 29)
        .unwrap_err();
    assert!(
        matches!(&e, FlagError::Invalid(m) if m.contains("silence period")),
        "{e}"
    );
    assert!(f.get("soon").unwrap().is_none() && f.get("short-silence").unwrap().is_none());
    // The database refuses the same rows even if the code did not.
    let mut app = env.app();
    let direct = app
        .query("insert into feature_flags (name, state, owner, created_at, notice_at, scheduled_disable_at, silence_days) values ('sneaky', 'enabled', 'o', 1, 1000, 1001, 30)", &[])
        .err()
        .unwrap();
    assert_eq!(direct.sqlstate(), Some("23514"));
    let direct = app
        .query("insert into feature_flags (name, state, owner, created_at, notice_at, scheduled_disable_at, silence_days) values ('sneaky', 'enabled', 'o', 1, 1000, 99999999, 5)", &[])
        .err()
        .unwrap();
    assert_eq!(direct.sqlstate(), Some("23514"));
}

#[test]
fn a_complaint_after_the_disable_blocks_removal_and_a_reenable_restarts_the_clock() {
    let env = Env::new();
    let f = env.flags();
    deprecate(&env, "quiet");
    env.set_time(T0 + 31 * DAY);
    f.run_scheduled().unwrap();
    // A complaint during the silence period.
    env.set_time(T0 + 40 * DAY);
    f.escalate(&person(), "quiet", "finance still uses this on the 1st")
        .unwrap();
    env.set_time(T0 + 61 * DAY + 1);
    assert!(matches!(
        f.removal_check("quiet"),
        Err(FlagError::RemovalBlocked(RemovalBlock::Escalated))
    ));
    assert!(matches!(
        f.archive(&person(), "quiet"),
        Err(FlagError::RemovalBlocked(RemovalBlock::Escalated))
    ));
    // One update brings it back, with no schedule left to flip it again.
    f.reenable(&person(), "quiet").unwrap();
    assert!(f.is_enabled("quiet").unwrap());
    let flag = f.get("quiet").unwrap().unwrap();
    assert_eq!(
        (
            flag.disabled_at,
            flag.removal_eligible_at,
            flag.scheduled_disable_at
        ),
        (None, None, None)
    );
    env.set_time(T0 + 500 * DAY);
    assert_eq!(f.run_scheduled().unwrap(), Vec::<String>::new());
    assert!(f.is_enabled("quiet").unwrap());
}

#[test]
fn a_complaint_during_the_notice_period_stops_the_disable_until_it_is_resolved() {
    let env = Env::new();
    let f = env.flags();
    deprecate(&env, "aged");
    env.set_time(T0 + 10 * DAY);
    f.escalate(&person(), "aged", "asked during the notice period")
        .unwrap();

    // The date comes and the flag stays on. Nothing is disabled behind the complaint's back.
    env.set_time(T0 + 31 * DAY);
    assert_eq!(f.run_scheduled().unwrap(), Vec::<String>::new());
    assert!(f.is_enabled("aged").unwrap());

    // A person settles it, and the overdue disable then runs.
    f.resolve_escalation(&person(), "aged", "finance moved to the new report")
        .unwrap();
    assert_eq!(f.run_scheduled().unwrap(), vec!["aged".to_string()]);
    env.set_time(T0 + 62 * DAY);
    f.removal_check("aged")
        .expect("a resolved complaint does not block removal");
    assert_eq!(
        f.history("aged").unwrap(),
        vec![
            "created:alice",
            "escalation:alice",
            "escalation_resolved:alice",
            "disabled:scheduler"
        ]
    );
}

#[test]
fn a_complaint_made_after_the_resolution_blocks_again() {
    let env = Env::new();
    let f = env.flags();
    deprecate(&env, "again");
    env.set_time(T0 + 5 * DAY);
    f.escalate(&person(), "again", "first").unwrap();
    f.resolve_escalation(&person(), "again", "settled").unwrap();
    env.set_time(T0 + 6 * DAY);
    f.escalate(&person(), "again", "second").unwrap();
    env.set_time(T0 + 31 * DAY);
    assert_eq!(f.run_scheduled().unwrap(), Vec::<String>::new());
    // Nothing to resolve means resolving is refused.
    f.resolve_escalation(&person(), "again", "settled").unwrap();
    assert!(matches!(
        f.resolve_escalation(&person(), "again", "settled again"),
        Err(FlagError::WrongState(_))
    ));
    assert!(matches!(
        f.resolve_escalation(&person(), "no-such-flag", "x"),
        Err(FlagError::NotFound)
    ));
    assert!(matches!(
        f.resolve_escalation(&person(), "again", "  "),
        Err(FlagError::Invalid(_))
    ));
}

#[test]
fn a_reenabled_flag_can_be_rescheduled_and_old_complaints_no_longer_count() {
    let env = Env::new();
    let f = env.flags();
    deprecate(&env, "second-chance");
    env.set_time(T0 + 31 * DAY);
    f.run_scheduled().unwrap();
    env.set_time(T0 + 40 * DAY);
    f.escalate(&person(), "second-chance", "still needed")
        .unwrap();
    f.reenable(&person(), "second-chance").unwrap();

    // Re-enabled with no schedule: it can be scheduled again, with the same 30 day rules.
    let now = T0 + 41 * DAY;
    env.set_time(now);
    assert!(matches!(
        f.reschedule(&person(), "second-chance", now, now + 10 * DAY),
        Err(FlagError::Invalid(_))
    ));
    assert!(matches!(
        f.reschedule(&person(), "second-chance", now - DAY, now + 40 * DAY),
        Err(FlagError::Invalid(_))
    ));
    f.reschedule(&person(), "second-chance", now, now + 30 * DAY)
        .unwrap();
    let flag = f.get("second-chance").unwrap().unwrap();
    assert_eq!(
        (flag.notice_at, flag.scheduled_disable_at),
        (now, Some(now + 30 * DAY))
    );

    // The old complaint predates the new notice, so it does not stop this disable or its removal.
    env.set_time(now + 31 * DAY);
    assert_eq!(
        f.run_scheduled().unwrap(),
        vec!["second-chance".to_string()]
    );
    env.set_time(now + 62 * DAY);
    f.removal_check("second-chance").unwrap();

    // Only an enabled flag can be rescheduled.
    assert!(matches!(
        f.reschedule(&person(), "second-chance", now + 70 * DAY, now + 110 * DAY),
        Err(FlagError::WrongState(_))
    ));
}

#[test]
fn a_table_made_before_the_new_events_existed_is_widened_without_losing_rows() {
    let env = Env::new();
    deprecate(&env, "kept");
    let mut admin = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_app"),
    ))
    .unwrap();
    // The earlier release's narrower check.
    admin
        .batch_execute(
            "ALTER TABLE feature_flag_events DROP CONSTRAINT feature_flag_events_action_check;
             ALTER TABLE feature_flag_events ADD CONSTRAINT feature_flag_events_action_check
                 CHECK (action IN ('created', 'disabled', 'reenabled', 'escalation', 'archived'))",
        )
        .unwrap();
    apply(&mut admin).unwrap();
    apply(&mut admin).unwrap();

    let f = env.flags();
    f.escalate(&person(), "kept", "x").unwrap();
    f.resolve_escalation(&person(), "kept", "settled").unwrap();
    assert_eq!(
        f.history("kept").unwrap(),
        vec![
            "created:alice",
            "escalation:alice",
            "escalation_resolved:alice"
        ]
    );
}

#[test]
fn only_a_person_with_the_scope_may_change_a_flag() {
    let env = Env::new();
    let f = env.flags();
    let cases = [
        (
            "an agent",
            Approver {
                id: "bot".into(),
                human: false,
                scopes: vec![SCOPE_WRITE.into()],
            },
        ),
        (
            "no scope",
            Approver {
                id: "bob".into(),
                human: true,
                scopes: vec!["other:write".into()],
            },
        ),
        (
            "no id",
            Approver {
                id: String::new(),
                human: true,
                scopes: vec![SCOPE_WRITE.into()],
            },
        ),
    ];
    for (label, who) in &cases {
        let e = f
            .create_deprecation(who, "nope", "o", T0, T0 + 30 * DAY, 30)
            .unwrap_err();
        assert!(matches!(e, FlagError::Forbidden(_)), "{label}: {e}");
    }
    deprecate(&env, "guarded");
    env.set_time(T0 + 31 * DAY);
    f.run_scheduled().unwrap();
    for (label, who) in &cases {
        assert!(
            matches!(f.reenable(who, "guarded"), Err(FlagError::Forbidden(_))),
            "{label}"
        );
        assert!(
            matches!(
                f.escalate(who, "guarded", "x"),
                Err(FlagError::Forbidden(_))
            ),
            "{label}"
        );
        assert!(
            matches!(f.archive(who, "guarded"), Err(FlagError::Forbidden(_))),
            "{label}"
        );
    }
    assert!(f.get("nope").unwrap().is_none());
    assert_eq!(f.get("guarded").unwrap().unwrap().state, "disabled");
}

#[test]
fn state_moves_only_forward_and_unknown_flags_never_open() {
    let env = Env::new();
    let f = env.flags();
    assert!(
        matches!(f.is_enabled("missing"), Err(FlagError::NotFound)),
        "a typo fails closed"
    );
    assert!(matches!(
        f.reenable(&person(), "missing"),
        Err(FlagError::WrongState(_))
    ));
    assert!(matches!(
        f.escalate(&person(), "missing", "x"),
        Err(FlagError::NotFound)
    ));
    assert!(matches!(
        f.archive(&person(), "missing"),
        Err(FlagError::NotFound)
    ));
    deprecate(&env, "twice");
    let again = f
        .create_deprecation(&person(), "twice", "o", T0, T0 + 30 * DAY, 30)
        .unwrap_err();
    assert!(matches!(again, FlagError::WrongState(_)), "{again}");
    assert!(
        matches!(
            f.reenable(&person(), "twice"),
            Err(FlagError::WrongState(_))
        ),
        "an enabled flag is not re-enabled"
    );
    // An archived flag cannot come back.
    env.set_time(T0 + 31 * DAY);
    f.run_scheduled().unwrap();
    env.set_time(T0 + 61 * DAY);
    f.archive(&person(), "twice").unwrap();
    assert!(matches!(
        f.reenable(&person(), "twice"),
        Err(FlagError::WrongState(_))
    ));
    assert!(matches!(
        f.archive(&person(), "twice"),
        Err(FlagError::RemovalBlocked(RemovalBlock::NotDisabled))
    ));
    assert!(!f.is_enabled("twice").unwrap());
}

#[test]
fn rows_are_never_deleted_and_history_is_append_only_for_every_role() {
    let env = Env::new();
    let f = env.flags();
    deprecate(&env, "kept");
    let mut app = env.app();
    let del = app
        .query("delete from feature_flags where name = 'kept'", &[])
        .err()
        .unwrap();
    assert!(del.to_string().contains("never deleted"), "{del}");
    for sql in [
        "update feature_flag_events set actor = 'mallory'",
        "delete from feature_flag_events",
    ] {
        let e = app.query(sql, &[]).err().unwrap();
        assert!(e.to_string().contains("append-only"), "{sql}: {e}");
    }
    // The owner is bound by the triggers too, since they run for everyone.
    let mut admin = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_app"),
    ))
    .unwrap();
    assert!(admin.query("delete from feature_flag_events", &[]).is_err());
    assert_eq!(f.history("kept").unwrap(), vec!["created:alice"]);
    assert!(f.get("kept").unwrap().is_some());
}

#[test]
fn two_schedulers_flip_a_flag_once_and_write_one_event() {
    let env = Env::new();
    deprecate(&env, "raced");
    env.set_time(T0 + 31 * DAY);
    let handles: Vec<_> = (0..6)
        .map(|_| {
            let f = env.flags();
            std::thread::spawn(move || f.run_scheduled().unwrap().len())
        })
        .collect();
    let flipped: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
    assert_eq!(flipped, 1);
    assert_eq!(
        env.flags().history("raced").unwrap(),
        vec!["created:alice", "disabled:scheduler"]
    );
}

#[test]
fn a_change_and_its_event_succeed_or_fail_together() {
    let env = Env::new();
    let f = env.flags();
    deprecate(&env, "atomic");
    // Make the event insert fail, and see that the flag change rolls back with it.
    let mut admin = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_app"),
    ))
    .unwrap();
    admin
        .batch_execute("alter table feature_flag_events add constraint refuse_disabled check (action <> 'disabled')")
        .unwrap();
    env.set_time(T0 + 31 * DAY);
    assert!(f.run_scheduled().is_err());
    assert!(f.is_enabled("atomic").unwrap(), "no half-applied flip");
    // Positive control: without the constraint the same call works.
    admin
        .batch_execute("alter table feature_flag_events drop constraint refuse_disabled")
        .unwrap();
    assert_eq!(f.run_scheduled().unwrap(), vec!["atomic".to_string()]);
}

#[test]
fn bad_names_and_details_are_refused() {
    let env = Env::new();
    let f = env.flags();
    for bad in [
        "",
        "Upper",
        "1start",
        "has space",
        &"x".repeat(65),
        "semi;colon",
    ] {
        assert!(
            f.create_deprecation(&person(), bad, "o", T0, T0 + 30 * DAY, 30)
                .is_err(),
            "{bad}"
        );
    }
    assert!(f
        .create_deprecation(&person(), "fine.name-1_x", "o", T0, T0 + 30 * DAY, 30)
        .is_ok());
    assert!(f
        .create_deprecation(&person(), "no-owner", "", T0, T0 + 30 * DAY, 30)
        .is_err());
    assert!(matches!(
        f.escalate(&person(), "fine.name-1_x", "  "),
        Err(FlagError::Invalid(_))
    ));
    assert!(matches!(
        f.escalate(&person(), "fine.name-1_x", &"x".repeat(2001)),
        Err(FlagError::Invalid(_))
    ));
}

#[test]
fn a_complaint_in_the_same_second_as_the_disable_still_blocks_removal() {
    let env = Env::new();
    let f = env.flags();
    deprecate(&env, "edge");
    env.set_time(T0 + 30 * DAY);
    f.run_scheduled().unwrap();
    f.escalate(
        &person(),
        "edge",
        "objection in the very second it went dark",
    )
    .unwrap();
    env.set_time(T0 + 60 * DAY);
    assert!(matches!(
        f.removal_check("edge"),
        Err(FlagError::RemovalBlocked(RemovalBlock::Escalated))
    ));
}

#[test]
fn racing_archives_succeed_once_and_leave_one_event() {
    let env = Env::new();
    deprecate(&env, "raced-archive");
    env.set_time(T0 + 31 * DAY);
    env.flags().run_scheduled().unwrap();
    env.set_time(T0 + 61 * DAY);
    // Slow every update so all six pass the eligibility check before the first one commits.
    Connection::connect(&opts(&env.pg, USER, &env.pg.password, &env.pg.name("superfield_app")))
        .unwrap()
        .batch_execute(
            "create function slow_update() returns trigger language plpgsql as $$ begin perform pg_sleep(0.6); return new; end $$;
             create trigger slow_update before update on feature_flags for each row execute function slow_update();",
        )
        .unwrap();
    let handles: Vec<_> = (0..6)
        .map(|_| {
            let f = env.flags();
            std::thread::spawn(move || f.archive(&person(), "raced-archive").is_ok())
        })
        .collect();
    let wins = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|w| *w)
        .count();
    assert_eq!(wins, 1);
    let history = env.flags().history("raced-archive").unwrap();
    assert_eq!(
        history
            .iter()
            .filter(|h| h.starts_with("archived:"))
            .count(),
        1
    );
}
