//! Recurring schedules and the API-server sweep against real Postgres (plan: melt-queue-schedule-sweep).
//!
//! Blueprint TQ-P-006, TQ-D-010, TQ-D-011 and the TQ-D-010 checklist: a schedule row attributed to a person,
//! swept by two replicas against one database, gives exactly one task per due window with the person's
//! `created_by` and a `cron:<id>:<RFC 3339>` key. A failed insert leaves `next_fire_at` unchanged.
//!
//! The clock is an argument, so nothing sleeps. Postgres comes from `melt_runtime::testpg`, which fails the
//! test loudly when it cannot start; run with `MELT_REQUIRE_REAL_QUEUE=1` as the other real-queue tests are.
//! Evidence class: ADVISORY (developer-host rootless Postgres, no protected profile).

use melt_core::Redacted;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::schedules::{fire_key, next_after, parse_spec, NewSchedule};
use melt_queue::{apply, NewTask, Queue, QueueError};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use serde_json::{json, Value};
use std::sync::{Arc, Barrier};

/// 2026-11-04T00:00:00Z, a multiple of 300.
const T0: i64 = 1_793_750_400;
const EVERY: &str = "every 300s";
const JOB: &str = "nightly.recompute";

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
        let env = Env { pg };
        apply(&mut env.admin()).unwrap();
        env
    }

    /// A fresh queue on its own pool, as one API replica holds.
    fn queue(&self) -> Queue {
        Queue::new(Pool::new(
            opts(
                &self.pg,
                &self.pg.name("app_rw"),
                "pw",
                &self.pg.name("superfield_app"),
            ),
            4,
        ))
    }

    fn admin(&self) -> Connection {
        Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_app"),
        ))
        .unwrap()
    }

    fn sql(&self, sql: &str) {
        self.admin().batch_execute(sql).unwrap();
    }

    fn rows(&self, sql: &str, params: &[Option<&str>]) -> Vec<Vec<Option<String>>> {
        self.admin().query(sql, params).unwrap().rows
    }

    fn scalar(&self, sql: &str, params: &[Option<&str>]) -> Option<String> {
        self.rows(sql, params)[0][0].clone()
    }

    fn count(&self, sql: &str, params: &[Option<&str>]) -> usize {
        self.scalar(sql, params).unwrap().parse().unwrap()
    }

    /// Tasks fired for `schedule` in the window due at `due`. The prefix also matches a defeat-run key, which
    /// has a nonce after it.
    fn window_tasks(&self, schedule: &str, due: i64) -> usize {
        let prefix = format!("{}%", fire_key(schedule, due));
        self.count(
            "select count(*)::text from task_queue where idempotency_key like $1",
            &[Some(&prefix)],
        )
    }

    fn tasks(&self) -> usize {
        self.count("select count(*)::text from task_queue", &[])
    }

    /// `(last_fired_at, next_fire_at)` of a schedule, in Unix seconds.
    fn times(&self, schedule: &str) -> (Option<i64>, i64) {
        let r = self.rows(
            "select extract(epoch from last_fired_at)::bigint::text, extract(epoch from next_fire_at)::bigint::text
             from cron_schedules where id = $1::uuid",
            &[Some(schedule)],
        );
        (
            r[0][0].as_ref().map(|s| s.parse().unwrap()),
            r[0][1].as_ref().unwrap().parse().unwrap(),
        )
    }
}

fn payload() -> Value {
    json!({"report_id": "r-1"})
}

/// A schedule written by `who` at `now`.
fn create(q: &Queue, who: &str, now: i64) -> Result<String, QueueError> {
    let p = payload();
    q.create_schedule(
        &NewSchedule {
            created_by: who,
            agent_type: "etl",
            job_type: JOB,
            payload_template: &p,
            cron_expr: EVERY,
            timezone: "UTC",
        },
        now,
    )
}

/// The first window of a schedule created at `T0`.
const DUE: i64 = T0 + 300;

#[test]
fn sweep_fires_once_with_created_by() {
    let env = Env::new();
    let q = env.queue();
    let id = create(&q, "user-a", T0).unwrap();
    assert_eq!(
        env.times(&id),
        (None, DUE),
        "the first window is the next instant"
    );
    // Not yet due: nothing.
    assert!(q.sweep_schedules(DUE - 1).unwrap().fired.is_empty());
    assert_eq!(env.tasks(), 0);

    let tick = q.sweep_schedules(DUE).unwrap();
    assert_eq!(tick.fired.len(), 1);
    assert!(tick.fired[0].task_id.is_some());
    assert_eq!(env.tasks(), 1);
    let row = &env.rows(
        "select agent_type, job_type, payload::text, created_by, idempotency_key, status from task_queue",
        &[],
    )[0];
    assert_eq!(row[0].as_deref(), Some("etl"));
    assert_eq!(row[1].as_deref(), Some(JOB));
    assert_eq!(
        serde_json::from_str::<Value>(row[2].as_deref().unwrap()).unwrap(),
        payload()
    );
    assert_eq!(
        row[3].as_deref(),
        Some("user-a"),
        "created_by is the person's"
    );
    let key = format!("cron:{id}:2026-11-04T00:05:00Z");
    assert_eq!(row[4].as_deref(), Some(key.as_str()));
    assert_eq!(fire_key(&id, DUE), key);
    assert_eq!(row[5].as_deref(), Some("pending"));
}

#[test]
fn sweep_advances_and_does_not_refire() {
    let env = Env::new();
    let q = env.queue();
    let id = create(&q, "user-a", T0).unwrap();
    q.sweep_schedules(DUE).unwrap();
    let next = next_after(parse_spec(EVERY).unwrap(), 0, DUE);
    assert_eq!(next, DUE + 300);
    assert_eq!(env.times(&id), (Some(DUE), next));
    // A second tick before the next instant adds nothing.
    assert!(q.sweep_schedules(DUE).unwrap().fired.is_empty());
    assert!(q.sweep_schedules(next - 1).unwrap().fired.is_empty());
    assert_eq!(env.tasks(), 1);
    // The next instant fires the next window, once.
    assert_eq!(q.sweep_schedules(next).unwrap().fired.len(), 1);
    assert_eq!(env.tasks(), 2);
    assert_eq!(env.window_tasks(&id, DUE), 1);
    assert_eq!(env.window_tasks(&id, next), 1);
}

/// Two replicas, each with its own pool, tick the same due window at once. Both read the due rows before
/// either writes. Returns the tasks for that window.
fn two_instances(defeat: bool) -> usize {
    let env = Env::new();
    let id = create(&env.queue(), "user-a", T0).unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let sweeper = || {
        let mut q = env.queue();
        q.pause_sweep_after_select_for_test(Arc::clone(&barrier));
        if defeat {
            q.defeat_schedule_exactly_once_for_test();
        }
        q
    };
    let (a, b) = (sweeper(), sweeper());
    std::thread::scope(|s| {
        let ha = s.spawn(|| a.sweep_schedules(DUE));
        let hb = s.spawn(|| b.sweep_schedules(DUE));
        ha.join().unwrap().unwrap();
        hb.join().unwrap().unwrap();
    });
    if !defeat {
        assert_eq!(env.times(&id), (Some(DUE), DUE + 300));
    }
    env.window_tasks(&id, DUE)
}

#[test]
fn two_instances_fire_one_window() {
    assert_eq!(
        two_instances(false),
        1,
        "one task per window across replicas"
    );
}

/// A tick that dies between the task insert and the advance, then a fresh queue over the same database
/// ticks the same window. Returns the tasks for that window, and the environment for further checks.
fn restart(defeat: bool) -> (Env, String, usize) {
    let env = Env::new();
    let id = create(&env.queue(), "user-a", T0).unwrap();
    // The advance fails, as if the replica died after the insert.
    env.sql("ALTER TABLE cron_schedules ADD CONSTRAINT crash_mid_tick CHECK (last_fired_at IS NULL) NOT VALID");
    {
        let mut q = env.queue();
        if defeat {
            q.defeat_schedule_exactly_once_for_test();
        }
        assert!(q.sweep_schedules(DUE).is_err());
    }
    env.sql("ALTER TABLE cron_schedules DROP CONSTRAINT crash_mid_tick");
    let mut q = env.queue();
    if defeat {
        q.defeat_schedule_exactly_once_for_test();
    }
    q.sweep_schedules(DUE).unwrap();
    let n = env.window_tasks(&id, DUE);
    (env, id, n)
}

#[test]
fn restart_and_missed_windows_fire_once() {
    let (env, id, n) = restart(false);
    assert_eq!(n, 1, "a crash and a restart fire the window once");
    assert_eq!(env.times(&id), (Some(DUE), DUE + 300));
    // Another fresh replica at the same instant adds nothing.
    env.queue().sweep_schedules(DUE).unwrap();
    assert_eq!(env.tasks(), 1);

    // The API was down for several windows. On return the schedule fires once, not once per missed window.
    let back = DUE + 5 * 300 + 10;
    let tick = env.queue().sweep_schedules(back).unwrap();
    assert_eq!(tick.fired.len(), 1);
    assert_eq!(
        tick.fired[0].due,
        DUE + 300,
        "the window that was due fires"
    );
    assert_eq!(env.tasks(), 2);
    let next = next_after(parse_spec(EVERY).unwrap(), 0, back);
    assert_eq!(next, DUE + 6 * 300);
    assert_eq!(env.times(&id), (Some(back), next));
    assert!(env.queue().sweep_schedules(back).unwrap().fired.is_empty());
    assert_eq!(env.tasks(), 2);
}

#[test]
fn failed_insert_rolls_back_the_advance() {
    let env = Env::new();
    let q = env.queue();
    let id = create(&q, "user-a", T0).unwrap();
    env.sql(&format!(
        "ALTER TABLE task_queue ADD CONSTRAINT refuse_job CHECK (job_type <> '{JOB}') NOT VALID"
    ));
    assert!(q.sweep_schedules(DUE).is_err());
    assert_eq!(env.tasks(), 0);
    assert_eq!(
        env.times(&id),
        (None, DUE),
        "the advance rolled back with the insert"
    );
    env.sql("ALTER TABLE task_queue DROP CONSTRAINT refuse_job");
    // The next tick retries the same window.
    let tick = q.sweep_schedules(DUE + 30).unwrap();
    assert_eq!(tick.fired.len(), 1);
    assert_eq!(tick.fired[0].due, DUE);
    assert_eq!(env.tasks(), 1);
    assert_eq!(env.window_tasks(&id, DUE), 1);
    assert_eq!(env.times(&id), (Some(DUE + 30), DUE + 300));
}

#[test]
fn disabled_schedule_does_not_fire() {
    let env = Env::new();
    let q = env.queue();
    let id = create(&q, "user-a", T0).unwrap();
    q.set_schedule_enabled(&id, false, T0).unwrap();
    assert!(q.sweep_schedules(DUE).unwrap().fired.is_empty());
    assert!(q.sweep_schedules(DUE + 900).unwrap().fired.is_empty());
    assert_eq!(env.tasks(), 0);
    // Re-enabled after its windows passed: it fires on its next due instant, not for the windows it was off.
    let on = DUE + 910;
    q.set_schedule_enabled(&id, true, on).unwrap();
    let next = next_after(parse_spec(EVERY).unwrap(), 0, on);
    assert_eq!(env.times(&id), (None, next));
    assert!(q.sweep_schedules(on).unwrap().fired.is_empty());
    assert_eq!(env.tasks(), 0);
    let tick = q.sweep_schedules(next).unwrap();
    assert_eq!(tick.fired.len(), 1);
    assert_eq!(env.window_tasks(&id, next), 1);
    // Enabling an enabled schedule does not move it.
    q.set_schedule_enabled(&id, true, next + 1).unwrap();
    assert_eq!(env.times(&id), (Some(next), next + 300));
}

#[test]
fn schedule_requires_a_human_created_by() {
    let env = Env::new();
    let q = env.queue();
    for who in ["", "   ", "\t"] {
        assert!(
            matches!(create(&q, who, T0), Err(QueueError::Invalid(_))),
            "{who:?}"
        );
    }
    assert_eq!(
        env.count("select count(*)::text from cron_schedules", &[]),
        0,
        "no row is written"
    );
    // The table refuses it too, so no writer can store a schedule that fires as nobody.
    let direct = env.admin().query(
        "insert into cron_schedules (agent_type, job_type, cron_expr, created_by, next_fire_at) values ('etl', 'x', 'every 300s', ' ', now())",
        &[],
    );
    assert!(direct.is_err());
    assert_eq!(
        env.count("select count(*)::text from cron_schedules", &[]),
        0
    );
    // Every task the sweep makes carries its schedule's person, never another identity.
    create(&q, "user-a", T0).unwrap();
    create(&q, "user-b", T0).unwrap();
    q.sweep_schedules(DUE).unwrap();
    let who: Vec<String> = env
        .rows("select created_by from task_queue order by created_by", &[])
        .into_iter()
        .map(|r| r[0].clone().unwrap())
        .collect();
    assert_eq!(who, vec!["user-a", "user-b"]);
}

#[test]
fn defeat_run_double_fires() {
    // With the nonce in the key and no transaction or row lock, the exactly-once assertions fail.
    let two = two_instances(true);
    assert!(
        two > 1,
        "defeat run: two replicas fired {two} tasks for one window"
    );
    let (_env, _id, after_restart) = restart(true);
    assert!(
        after_restart > 1,
        "defeat run: a crash and a restart fired {after_restart} tasks for one window"
    );
}

#[test]
fn ddl_upgrade_is_idempotent() {
    let env = Env::new();
    // A database from before this change: task_queue with no created_by and no cron_schedules.
    env.sql("DROP TABLE cron_schedules; ALTER TABLE task_queue DROP COLUMN created_by");
    let q = env.queue();
    q.enqueue(&NewTask::new(
        "etl",
        "old",
        &json!({"doc_id": "d1"}),
        "old:d1",
    ))
    .unwrap();
    // `apply` only creates. An existing database gains the column from the schema migration.
    let schema = melt_data::converge::Schema::new(1, melt_queue::QUEUE_DDL.iter().copied());
    melt_data::converge::apply(&mut env.admin(), &schema).expect("migrate an existing task_queue");
    let again = melt_data::converge::apply(&mut env.admin(), &schema).expect("migrate again");
    assert_eq!(again.statements, Vec::<String>::new());
    assert_eq!(
        env.count(
            "select count(*)::text from information_schema.columns where table_name = 'task_queue' and column_name = 'created_by'",
            &[],
        ),
        1
    );
    assert_eq!(
        env.rows("select job_type, created_by from task_queue", &[]),
        vec![vec![Some("old".to_string()), None]],
        "the existing task survives with no created_by"
    );
    // The upgraded database fires a schedule.
    let id = create(&q, "user-a", T0).unwrap();
    q.sweep_schedules(DUE).unwrap();
    assert_eq!(env.window_tasks(&id, DUE), 1);
}

/// The API handler's hosted sweep reads the clock it is given (feature melt-scheduled-backup-hosting-and-native):
/// held before the window it fires nothing, and advanced past one period it fires the window once.
#[test]
fn the_hosted_sweep_fires_a_window_once_its_clock_passes_it() {
    use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
    use std::time::{Duration, Instant};
    let env = Env::new();
    let q = Arc::new(env.queue());
    let id = create(&q, "user-a", T0).unwrap();
    let now = Arc::new(AtomicI64::new(DUE - 1));
    let clock = {
        let now = Arc::clone(&now);
        Arc::new(move || now.load(Ordering::SeqCst))
    };
    let handler = melt_queue::api::WorkerApiHandler::new(Arc::clone(&q));
    let stop = Arc::new(AtomicBool::new(false));
    let sweep = handler
        .spawn_schedule_sweep_with_clock(Duration::from_millis(50), Arc::clone(&stop), clock)
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(env.tasks(), 0, "a window fired before its clock reached it");
    now.store(DUE + 1, Ordering::SeqCst);
    let end = Instant::now() + Duration::from_secs(20);
    while env.window_tasks(&id, DUE) == 0 {
        assert!(
            Instant::now() < end,
            "the hosted sweep never fired the window"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // More ticks at the same clock add nothing.
    std::thread::sleep(Duration::from_millis(300));
    stop.store(true, Ordering::SeqCst);
    sweep.join().unwrap();
    assert_eq!(env.window_tasks(&id, DUE), 1);
    assert_eq!(env.tasks(), 1);
    // A zero interval is refused and starts nothing.
    assert!(handler
        .spawn_schedule_sweep_with_clock(
            Duration::ZERO,
            Arc::new(AtomicBool::new(false)),
            Arc::new(|| 0)
        )
        .is_err());
}

// ---- disabled accounts (feature melt-queue-sweep-skips-disabled-accounts, TQ-P-006) ----------------------------

/// The app's disabled-account list, as a test holds it: a person is disabled while their name is in the set.
#[derive(Clone, Default)]
struct Disabled(Arc<std::sync::Mutex<std::collections::HashSet<String>>>);

impl Disabled {
    fn set(&self, who: &str, disabled: bool) {
        let mut s = self.0.lock().unwrap();
        if disabled {
            s.insert(who.to_string());
        } else {
            s.remove(who);
        }
    }

    fn check(&self) -> melt_queue::schedules::DisabledCheck {
        let s = Arc::clone(&self.0);
        Arc::new(move |who: &str| s.lock().unwrap().contains(who))
    }
}

/// A disabled person's schedule over two ticks and a re-enable. Returns how many tasks it fired while they were
/// disabled. The real run asserts the rest; the defeat run only counts.
fn disabled_person_scenario(defeat: bool) -> usize {
    let env = Env::new();
    let mut q = env.queue();
    if defeat {
        q.defeat_schedule_disabled_check_for_test();
    }
    let a = create(&q, "user-a", T0).unwrap();
    let b = create(&q, "user-b", T0).unwrap();
    let disabled = Disabled::default();
    disabled.set("user-a", true);
    let check = disabled.check();
    let first = q.sweep_schedules_skipping(DUE, &*check).unwrap();
    let later = q.sweep_schedules_skipping(DUE + 900, &*check).unwrap();
    let fired_while_disabled = env.window_tasks(&a, DUE) + env.window_tasks(&a, DUE + 300);
    if defeat {
        return fired_while_disabled;
    }
    // The enabled person still fires; the disabled one makes no task and stays due at its first window.
    assert_eq!(first.fired.len(), 1);
    assert_eq!(first.fired[0].schedule_id, b);
    assert_eq!(first.skipped, vec![a.clone()]);
    assert_eq!(later.skipped, vec![a.clone()]);
    assert_eq!(env.window_tasks(&b, DUE), 1);
    assert_eq!(
        env.times(&a),
        (None, DUE),
        "a skipped row is neither fired nor advanced"
    );
    // Enabled again: the first tick fires it once, for the window it was due at, and moves it past now. The
    // windows that passed while the person was disabled do not each fire.
    let back = DUE + 910;
    disabled.set("user-a", false);
    let tick = q.sweep_schedules_skipping(back, &*check).unwrap();
    let mine: Vec<_> = tick.fired.iter().filter(|f| f.schedule_id == a).collect();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].due, DUE);
    assert_eq!(mine[0].created_by, "user-a");
    assert!(tick.skipped.is_empty());
    let next = next_after(parse_spec(EVERY).unwrap(), 0, back);
    assert_eq!(env.times(&a), (Some(back), next));
    assert!(q
        .sweep_schedules_skipping(back, &*check)
        .unwrap()
        .fired
        .is_empty());
    assert_eq!(
        env.count(
            "select count(*)::text from task_queue where created_by = 'user-a'",
            &[]
        ),
        1,
        "no catch-up storm: one task on return"
    );
    fired_while_disabled
}

#[test]
fn a_disabled_persons_schedule_makes_no_task_and_fires_once_when_enabled() {
    assert_eq!(disabled_person_scenario(false), 0);
}

#[test]
fn defeat_run_ignoring_the_disabled_check_fires_for_a_disabled_person() {
    let fired = disabled_person_scenario(true);
    assert!(
        fired > 0,
        "defeat run: with the check ignored a disabled person's schedule fired {fired} tasks"
    );
}

/// More disabled rows than one tick's limit, all due before an enabled person's row, do not starve it.
#[test]
fn disabled_rows_do_not_starve_an_enabled_persons_schedule() {
    use melt_queue::schedules::MAX_PER_TICK;
    let env = Env::new();
    let q = env.queue();
    let n = (MAX_PER_TICK + 5).to_string();
    let due = DUE.to_string();
    env.admin()
        .query(
            "insert into cron_schedules (agent_type, job_type, cron_expr, created_by, next_fire_at)
             select 'etl', 'nightly.recompute', 'every 300s', 'user-off', to_timestamp($2::bigint)
             from generate_series(1, $1::int)",
            &[Some(&n), Some(&due)],
        )
        .unwrap();
    let on = create(&q, "user-on", DUE).unwrap();
    let disabled = Disabled::default();
    disabled.set("user-off", true);
    let tick = q
        .sweep_schedules_skipping(DUE + 300, &*disabled.check())
        .unwrap();
    assert_eq!(tick.skipped.len(), MAX_PER_TICK + 5);
    assert_eq!(tick.fired.len(), 1);
    assert_eq!(tick.fired[0].schedule_id, on);
    assert_eq!(env.tasks(), 1);
}

/// The API handler's hosted sweep takes the app's check: a disabled person's row waits, and fires once after the
/// app reports them enabled.
#[test]
fn the_hosted_sweep_skips_a_disabled_person_until_enabled() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    let env = Env::new();
    let q = Arc::new(env.queue());
    let a = create(&q, "user-a", T0).unwrap();
    let b = create(&q, "user-b", T0).unwrap();
    let disabled = Disabled::default();
    disabled.set("user-a", true);
    let handler = melt_queue::api::WorkerApiHandler::new(Arc::clone(&q));
    let stop = Arc::new(AtomicBool::new(false));
    let sweep = handler
        .spawn_schedule_sweep_skipping_with_clock(
            Duration::from_millis(50),
            Arc::clone(&stop),
            Arc::new(|| DUE + 1),
            disabled.check(),
        )
        .unwrap();
    let wait_for = |id: &str| {
        let end = Instant::now() + Duration::from_secs(20);
        while env.window_tasks(id, DUE) == 0 {
            assert!(Instant::now() < end, "the hosted sweep never fired {id}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    wait_for(&b);
    // Several more ticks pass while user-a is disabled.
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        env.window_tasks(&a, DUE),
        0,
        "a disabled person's schedule fired"
    );
    assert_eq!(env.times(&a), (None, DUE));
    disabled.set("user-a", false);
    wait_for(&a);
    std::thread::sleep(Duration::from_millis(300));
    stop.store(true, Ordering::SeqCst);
    sweep.join().unwrap();
    assert_eq!(env.window_tasks(&a, DUE), 1);
    assert_eq!(env.tasks(), 2);
    // A zero interval is refused and starts nothing.
    assert!(handler
        .spawn_schedule_sweep_skipping(
            Duration::ZERO,
            Arc::new(AtomicBool::new(false)),
            disabled.check()
        )
        .is_err());
}
