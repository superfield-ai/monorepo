//! The ingest runner against real Postgres, one test per blueprint checklist item.

use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_etl::reconcile::{
    check_against_source, check_run, mark_reprocessed, quarantined, quarantined_raw, read_payload,
};
use melt_etl::store::apply;
use melt_etl::{
    Budget, Config, Cursor, EtlError, Fetched, Hooks, Item, NoHooks, PoisonPolicy, Runner, Source,
    SourceError, Status, VecSource,
};
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use std::sync::Arc;
use std::time::Duration;

const KEY_ID: &str = "etl-raw";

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
    kms: Arc<Kms>,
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
        apply(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app")))
                .unwrap(),
        )
        .unwrap();
        Env {
            pg,
            kms: Arc::new(Kms::new(vec![(1, [9u8; 32])]).unwrap()),
        }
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

    fn admin(&self) -> Connection {
        Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_app"),
        ))
        .unwrap()
    }

    fn run_with(
        &self,
        source: &mut VecSource,
        cfg: Config,
        hooks: &mut dyn Hooks,
    ) -> Result<melt_etl::Report, EtlError> {
        let mut conn = self.app();
        Runner::new(&mut conn, self.kms.clone(), cfg).run(source, hooks)
    }

    fn run(&self, source: &mut VecSource) -> melt_etl::Report {
        self.run_with(source, Config::new(KEY_ID), &mut NoHooks)
            .unwrap()
    }

    fn scalar(&self, sql: &str) -> String {
        self.admin().query(sql, &[]).unwrap().rows[0][0]
            .clone()
            .unwrap()
    }

    fn cursor_of(&self, key: &str) -> (i64, i64) {
        let r = self.admin().query("select committed_pos::text, committed_tie::text from etl_journal where source_key = $1", &[Some(key)]).unwrap();
        (
            r.rows[0][0].as_deref().unwrap().parse().unwrap(),
            r.rows[0][1].as_deref().unwrap().parse().unwrap(),
        )
    }
}

fn cfg_batch(batch: usize) -> Config {
    Config {
        batch,
        ..Config::new(KEY_ID)
    }
}

#[test]
fn a_first_run_lands_everything_and_the_cursor_ends_at_the_last_item() {
    let env = Env::new();
    let mut src = VecSource::numbered("s1", "epoch-1", 25);
    let r = env.run_with(&mut src, cfg_batch(10), &mut NoHooks).unwrap();
    assert_eq!(
        (
            r.fetched,
            r.persisted,
            r.duplicates,
            r.quarantined,
            r.batches,
            r.status
        ),
        (25, 25, 0, 0, 3, Status::Completed)
    );
    assert_eq!(
        (
            r.started_from,
            r.ended_at,
            r.epoch.as_str(),
            r.epoch_rolled_over
        ),
        (Cursor::START, Cursor::new(25, 0), "epoch-1", false)
    );
    assert_eq!(env.cursor_of("s1"), (25, 0));
    assert_eq!(env.scalar("select count(*)::text from etl_raw"), "25");
    // Nothing left: the next run reads nothing and changes nothing.
    let again = env.run(&mut src);
    assert_eq!((again.fetched, again.persisted, again.batches), (0, 0, 0));
    assert_eq!(env.scalar("select count(*)::text from etl_raw"), "25");
}

#[test]
fn the_committed_cursor_is_strictly_increasing_across_runs_and_every_commit_is_in_the_history() {
    let env = Env::new();
    let mut src = VecSource::numbered("s1", "e", 50);
    let budget = Config {
        budget: Budget {
            max_items: Some(10),
            ..Budget::default()
        },
        ..cfg_batch(5)
    };
    for _ in 0..5 {
        env.run_with(&mut src, budget.clone(), &mut NoHooks)
            .unwrap();
    }
    let hist = env.admin().query("select committed_pos::text from etl_journal_history where source_key = 's1' order by id", &[]).unwrap().rows;
    let positions: Vec<i64> = hist
        .iter()
        .map(|r| r[0].as_deref().unwrap().parse().unwrap())
        .collect();
    assert!(
        positions.windows(2).all(|w| w[0] < w[1]),
        "strictly increasing: {positions:?}"
    );
    assert_eq!(
        (positions.first().copied(), positions.last().copied()),
        (Some(0), Some(50)),
        "the first entry is the epoch opening, the last is the end"
    );
    assert_eq!(
        env.scalar("select count(*)::text from etl_journal_history where source_key = 's1'"),
        "11"
    );
}

#[test]
fn a_crash_between_persist_and_commit_loses_nothing_and_duplicates_nothing() {
    struct CrashAtSecondBatch;
    impl Hooks for CrashAtSecondBatch {
        fn before_commit(&mut self, batch_no: u32) -> Result<(), String> {
            if batch_no == 2 {
                Err("simulated crash".into())
            } else {
                Ok(())
            }
        }
    }
    let env = Env::new();
    let mut src = VecSource::numbered("s1", "e", 30);
    let e = env
        .run_with(&mut src, cfg_batch(10), &mut CrashAtSecondBatch)
        .unwrap_err();
    assert!(matches!(e, EtlError::Aborted(_)), "{e}");
    // Batch one is durable. Batch two was rolled back with its rows, and the cursor stayed at the end of batch one.
    assert_eq!(env.cursor_of("s1"), (10, 0));
    assert_eq!(env.scalar("select count(*)::text from etl_raw"), "10");
    assert_eq!(
        env.scalar("select max(cursor_pos)::text from etl_raw"),
        "10",
        "no row from the crashed batch survived"
    );
    assert_eq!(env.scalar("select status from etl_runs"), "failed");
    // The next run resumes and finishes with every item exactly once.
    let r = env.run_with(&mut src, cfg_batch(10), &mut NoHooks).unwrap();
    assert_eq!(
        (r.persisted, r.duplicates, r.status),
        (20, 0, Status::Completed)
    );
    assert_eq!(env.scalar("select count(*)::text from etl_raw"), "30");
    assert_eq!(
        env.scalar("select count(distinct item_id)::text from etl_raw"),
        "30"
    );
}

#[test]
fn replaying_a_batch_leaves_one_copy() {
    let env = Env::new();
    let mut src = VecSource::numbered("s1", "e", 20);
    env.run(&mut src);
    // Rewind the journal by hand, as a lost commit would, and run again with the same items on offer.
    env.admin()
        .batch_execute("update etl_journal set committed_pos = 5 where source_key = 's1'")
        .unwrap();
    let r = env.run(&mut src);
    assert_eq!(
        (r.fetched, r.persisted, r.duplicates),
        (15, 0, 15),
        "all fifteen were already there"
    );
    assert_eq!(env.scalar("select count(*)::text from etl_raw"), "20");
    assert_eq!(
        env.cursor_of("s1"),
        (20, 0),
        "and the cursor is forward again"
    );
}

#[test]
fn an_overlap_rereads_behind_the_cursor_without_moving_it_backward() {
    let env = Env::new();
    let mut src = VecSource::numbered("s1", "e", 20);
    env.run(&mut src);
    src.items.extend((21..=25).map(|i| {
        Fetched::Ok(Item {
            id: format!("m{i}"),
            cursor: Cursor::new(i, 0),
            payload: b"new".to_vec(),
        })
    }));
    let r = env
        .run_with(
            &mut src,
            Config {
                overlap: 5,
                ..cfg_batch(100)
            },
            &mut NoHooks,
        )
        .unwrap();
    assert_eq!(
        (r.fetched, r.persisted, r.duplicates),
        (10, 5, 5),
        "five re-read behind the cursor, five new"
    );
    assert_eq!(env.cursor_of("s1"), (25, 0));
    let hist = env
        .scalar("select string_agg(committed_pos::text, ',' order by id) from etl_journal_history");
    assert_eq!(
        hist, "0,20,25",
        "the overlap batch never wrote a smaller cursor"
    );
}

#[test]
fn overlap_replays_do_not_exhaust_the_new_item_budget() {
    let env = Env::new();
    let mut src = VecSource::numbered("budget-overlap", "e", 50);
    env.run(&mut src);
    src.items.extend((51..=60).map(|i| {
        Fetched::Ok(Item {
            id: format!("m{i}"),
            cursor: Cursor::new(i, 0),
            payload: b"new".to_vec(),
        })
    }));
    let report = env
        .run_with(
            &mut src,
            Config {
                overlap: 50,
                budget: Budget {
                    max_items: Some(10),
                    ..Budget::default()
                },
                ..cfg_batch(10)
            },
            &mut NoHooks,
        )
        .unwrap();
    assert_eq!(report.persisted, 10);
    assert_eq!(env.cursor_of("budget-overlap"), (60, 0));
}

#[test]
fn a_source_reset_opens_a_new_epoch_and_keeps_the_old_data() {
    let env = Env::new();
    let mut before = VecSource::numbered("s1", "uidvalidity-100", 5);
    env.run(&mut before);
    // The mailbox is rebuilt: same ids again, new identity.
    let mut after = VecSource::numbered("s1", "uidvalidity-200", 3);
    let r = env.run(&mut after);
    assert!(r.epoch_rolled_over);
    assert_eq!(
        (r.epoch.as_str(), r.started_from, r.persisted),
        ("uidvalidity-200", Cursor::START, 3)
    );
    assert_eq!(
        env.scalar("select count(*)::text from etl_raw"),
        "8",
        "5 from the old epoch and 3 from the new, same ids, both kept"
    );
    assert_eq!(
        env.scalar("select count(*)::text from etl_raw where epoch = 'uidvalidity-100'"),
        "5"
    );
    assert_eq!(
        env.scalar(
            "select (closed_at is not null)::text from etl_epochs where epoch = 'uidvalidity-100'"
        ),
        "true"
    );
    assert_eq!(
        env.scalar(
            "select (closed_at is null)::text from etl_epochs where epoch = 'uidvalidity-200'"
        ),
        "true"
    );
    assert_eq!(env.cursor_of("s1"), (3, 0));
    // Going back to the first identity is another rollover, not a resume of the old cursor.
    let back = env.run(&mut before);
    assert!(back.epoch_rolled_over);
}

#[test]
fn every_run_is_in_the_ledger_with_start_end_counts_status_and_errors() {
    let env = Env::new();
    let mut src = VecSource::numbered("s1", "e", 12);
    let ok = env.run_with(&mut src, cfg_batch(5), &mut NoHooks).unwrap();
    let row = env.admin().query("select status, start_pos::text, end_pos::text, expected::text, persisted::text, duplicates::text, quarantined::text, (ended_at is not null)::text, error from etl_runs where run_id = $1::uuid", &[Some(&ok.run_id)]).unwrap().rows[0].clone();
    let got: Vec<&str> = row.iter().map(|c| c.as_deref().unwrap_or("-")).collect();
    assert_eq!(
        got,
        ["completed", "0", "12", "12", "12", "0", "0", "true", "-"]
    );
}

#[test]
fn identity_failure_is_recorded_before_an_epoch_is_known() {
    struct Unavailable;
    impl Source for Unavailable {
        fn key(&self) -> String {
            "offline-mailbox".into()
        }
        fn identity(&mut self) -> Result<String, SourceError> {
            Err(SourceError::Unavailable("connection refused".into()))
        }
        fn fetch_after(&mut self, _: Cursor, _: usize) -> Result<Vec<Fetched>, SourceError> {
            panic!("fetch must not run after identity fails")
        }
        fn enumerate_after(
            &mut self,
            _: Cursor,
            _: usize,
        ) -> Result<Vec<(String, Cursor)>, SourceError> {
            panic!("enumeration must not run after identity fails")
        }
    }
    let env = Env::new();
    let mut conn = env.app();
    let error = Runner::new(&mut conn, env.kms.clone(), cfg_batch(5))
        .run(&mut Unavailable, &mut NoHooks)
        .unwrap_err();
    assert!(matches!(error, EtlError::Source(_)));
    let row = env
        .admin()
        .query(
            "select source_key, epoch, status, (ended_at is not null)::text, error from etl_runs",
            &[],
        )
        .unwrap()
        .rows[0]
        .clone();
    assert_eq!(row[0].as_deref(), Some("offline-mailbox"));
    assert_eq!(row[1].as_deref(), Some(""));
    assert_eq!(row[2].as_deref(), Some("failed"));
    assert_eq!(row[3].as_deref(), Some("true"));
    assert!(row[4].as_deref().unwrap().contains("connection refused"));
}

#[test]
fn a_failed_run_is_recorded_and_keeps_what_it_committed() {
    let env = Env::new();
    let mut src = VecSource::numbered("s1", "e", 30);
    let mut calls = 0;
    struct FailAfterTwoBatches<'a>(&'a mut i32);
    impl Hooks for FailAfterTwoBatches<'_> {
        fn before_commit(&mut self, _b: u32) -> Result<(), String> {
            *self.0 += 1;
            if *self.0 == 3 {
                Err("disk full".into())
            } else {
                Ok(())
            }
        }
    }
    let err = env
        .run_with(
            &mut src,
            cfg_batch(10),
            &mut FailAfterTwoBatches(&mut calls),
        )
        .unwrap_err();
    assert!(matches!(err, EtlError::Aborted(_)));
    let row = env
        .admin()
        .query("select status, error from etl_runs", &[])
        .unwrap()
        .rows[0]
        .clone();
    assert_eq!(
        (
            row[0].as_deref(),
            row[1].as_deref().map(|e| e.contains("disk full"))
        ),
        (Some("failed"), Some(true))
    );
    assert_eq!(
        env.cursor_of("s1"),
        (20, 0),
        "two batches were committed before the failure"
    );
}

#[test]
fn an_unreachable_source_fails_the_run_and_the_next_run_resumes() {
    let env = Env::new();
    let mut src = VecSource::numbered("s1", "e", 20);
    env.run_with(
        &mut src,
        Config {
            budget: Budget {
                max_items: Some(10),
                ..Budget::default()
            },
            ..cfg_batch(10)
        },
        &mut NoHooks,
    )
    .unwrap();
    src.fail_next_fetch = Some("connection reset".into());
    let e = env
        .run_with(&mut src, cfg_batch(10), &mut NoHooks)
        .unwrap_err();
    assert!(matches!(e, EtlError::Source(_)), "{e}");
    assert_eq!(env.cursor_of("s1"), (10, 0), "nothing advanced");
    assert_eq!(
        env.scalar("select count(*)::text from etl_runs where status = 'failed'"),
        "1"
    );
    let r = env.run(&mut src);
    assert_eq!((r.persisted, r.status), (10, Status::Completed));
}

#[test]
fn a_source_that_breaks_its_ordering_contract_is_refused_and_writes_nothing() {
    let env = Env::new();
    let items = vec![
        Fetched::Ok(Item {
            id: "a".into(),
            cursor: Cursor::new(5, 0),
            payload: vec![],
        }),
        Fetched::Ok(Item {
            id: "b".into(),
            cursor: Cursor::new(3, 0),
            payload: vec![],
        }),
    ];
    struct Shuffled(VecSource, Vec<Fetched>);
    impl melt_etl::Source for Shuffled {
        fn key(&self) -> String {
            self.0.key()
        }
        fn identity(&mut self) -> Result<String, melt_etl::SourceError> {
            self.0.identity()
        }
        fn fetch_after(
            &mut self,
            _a: Cursor,
            _l: usize,
        ) -> Result<Vec<Fetched>, melt_etl::SourceError> {
            Ok(self.1.clone())
        }
        fn enumerate_after(
            &mut self,
            a: Cursor,
            l: usize,
        ) -> Result<Vec<(String, Cursor)>, melt_etl::SourceError> {
            self.0.enumerate_after(a, l)
        }
    }
    let mut src = Shuffled(VecSource::numbered("s1", "e", 0), items);
    let mut conn = env.app();
    let e = Runner::new(&mut conn, env.kms.clone(), cfg_batch(10))
        .run(&mut src, &mut NoHooks)
        .unwrap_err();
    assert!(
        matches!(e, EtlError::Source(melt_etl::SourceError::Contract(_))),
        "{e}"
    );
    assert_eq!(env.scalar("select count(*)::text from etl_raw"), "0");
    assert_eq!(env.cursor_of("s1"), (0, 0));
}

#[test]
fn reconciliation_detects_a_row_deleted_from_the_sink() {
    let env = Env::new();
    let mut src = VecSource::numbered("s1", "e", 20);
    let r = env.run_with(&mut src, cfg_batch(10), &mut NoHooks).unwrap();
    let mut conn = env.app();
    let clean = check_run(&mut conn, &r.run_id).unwrap();
    assert_eq!(
        (
            clean.counts_add_up,
            clean.manifest_ids,
            clean.missing.clone()
        ),
        (true, 20, Vec::<String>::new())
    );
    assert!(
        check_against_source(&mut conn, &mut src, "e", Cursor::START)
            .unwrap()
            .is_empty()
    );

    env.admin()
        .batch_execute("delete from etl_raw where item_id in ('m7', 'm15')")
        .unwrap();
    let after = check_run(&mut conn, &r.run_id).unwrap();
    assert_eq!(after.missing, ["m15", "m7"], "level 2 finds them");
    let mut fresh = VecSource::numbered("s1", "e", 20);
    assert_eq!(
        check_against_source(&mut conn, &mut fresh, "e", Cursor::START).unwrap(),
        ["m7", "m15"],
        "and so does level 3, from the source's own listing"
    );
}

#[test]
fn reconciliation_checks_ledger_counts_against_written_rows() {
    let env = Env::new();
    let mut source = VecSource::numbered("s1", "e", 3);
    let run = env
        .run_with(&mut source, cfg_batch(10), &mut NoHooks)
        .unwrap();
    let mut conn = env.app();
    assert!(check_run(&mut conn, &run.run_id).unwrap().counts_add_up);
    env.admin()
        .query(
            "update etl_runs set persisted = persisted - 1, duplicates = duplicates + 1 where run_id = $1::uuid",
            &[Some(&run.run_id)],
        )
        .unwrap();
    assert!(
        !check_run(&mut conn, &run.run_id).unwrap().counts_add_up,
        "the ledger still adds up, but its persisted count no longer matches the sink"
    );
}

fn with_poison() -> VecSource {
    let mut items: Vec<Fetched> = (1..=10)
        .map(|i| {
            Fetched::Ok(Item {
                id: format!("m{i}"),
                cursor: Cursor::new(i, 0),
                payload: format!("item-{i}").into_bytes(),
            })
        })
        .collect();
    items[4] = Fetched::Bad {
        id: "m5".into(),
        cursor: Cursor::new(5, 0),
        reason: "unparseable header".into(),
        raw: Some(b"raw broken bytes".to_vec()),
    };
    VecSource::new("s1", "e", items)
}

#[test]
fn a_poison_item_is_quarantined_and_the_stream_continues() {
    let env = Env::new();
    let mut src = with_poison();
    let r = env.run_with(&mut src, cfg_batch(4), &mut NoHooks).unwrap();
    assert_eq!(
        (r.persisted, r.quarantined, r.status, r.ended_at),
        (9, 1, Status::Completed, Cursor::new(10, 0))
    );
    let mut conn = env.app();
    let q = quarantined(&mut conn, "s1").unwrap();
    assert_eq!(q.len(), 1);
    assert_eq!(
        (
            q[0].item_id.as_str(),
            q[0].reason.as_str(),
            q[0].cursor,
            q[0].reprocessed
        ),
        ("m5", "unparseable header", Cursor::new(5, 0), false)
    );
    assert_eq!(
        quarantined_raw(&mut conn, &env.kms, KEY_ID, "s1", "e", "m5")
            .unwrap()
            .as_deref(),
        Some(&b"raw broken bytes"[..])
    );
    assert!(
        env.scalar("select raw from etl_quarantine")
            .find("broken")
            .is_none(),
        "the raw bytes are encrypted at rest"
    );
    assert!(mark_reprocessed(&mut conn, "s1", "e", "m5").unwrap());
    assert!(
        !mark_reprocessed(&mut conn, "s1", "e", "m5").unwrap(),
        "only once"
    );
    // The run ledger still adds up, and a re-run does not quarantine it twice.
    assert!(check_run(&mut conn, &r.run_id).unwrap().counts_add_up);
    env.admin()
        .batch_execute("update etl_journal set committed_pos = 0")
        .unwrap();
    let again = env.run_with(&mut src, cfg_batch(4), &mut NoHooks).unwrap();
    assert_eq!(
        (again.persisted, again.quarantined, again.duplicates),
        (0, 0, 10)
    );
    assert_eq!(quarantined(&mut conn, "s1").unwrap().len(), 1);
}

#[test]
fn the_halt_policy_stops_at_the_poison_item_and_leaves_the_cursor_before_it() {
    let env = Env::new();
    let mut src = with_poison();
    let cfg = Config {
        poison: PoisonPolicy::Halt,
        ..cfg_batch(20)
    };
    let r = env.run_with(&mut src, cfg.clone(), &mut NoHooks).unwrap();
    assert_eq!(
        (r.status, r.persisted, r.quarantined, r.ended_at),
        (Status::Halted, 4, 0, Cursor::new(4, 0))
    );
    assert_eq!(env.cursor_of("s1"), (4, 0));
    assert_eq!(
        r.halt_reason.as_deref(),
        Some("item m5: unparseable header")
    );
    assert_eq!(
        env.admin()
            .query(
                "select error from etl_runs where run_id = $1::uuid",
                &[Some(&r.run_id)]
            )
            .unwrap()
            .rows[0][0]
            .as_deref(),
        Some("item m5: unparseable header")
    );
    assert_eq!(
        env.scalar("select count(*)::text from etl_quarantine"),
        "0",
        "halting does not quarantine, the operator decides"
    );
    let again = env.run_with(&mut src, cfg, &mut NoHooks).unwrap();
    assert_eq!(
        (again.status, again.persisted, again.ended_at),
        (Status::Halted, 0, Cursor::new(4, 0)),
        "it stays halted until something changes"
    );
    // A poison item first in the batch halts with nothing to commit.
    let mut first = VecSource::new(
        "s2",
        "e",
        vec![Fetched::Bad {
            id: "x".into(),
            cursor: Cursor::new(1, 0),
            reason: "bad".into(),
            raw: None,
        }],
    );
    let r = env
        .run_with(
            &mut first,
            Config {
                poison: PoisonPolicy::Halt,
                ..cfg_batch(5)
            },
            &mut NoHooks,
        )
        .unwrap();
    assert_eq!(
        (r.status, r.batches, r.ended_at),
        (Status::Halted, 0, Cursor::START)
    );
    assert_eq!(r.halt_reason.as_deref(), Some("item x: bad"));
}

#[test]
fn a_budget_ends_a_run_cleanly_and_the_next_run_resumes() {
    let env = Env::new();
    let mut src = VecSource::numbered("s1", "e", 100);
    let cfg = Config {
        budget: Budget {
            max_items: Some(10),
            ..Budget::default()
        },
        ..cfg_batch(4)
    };
    let first = env.run_with(&mut src, cfg.clone(), &mut NoHooks).unwrap();
    assert_eq!(
        (first.status, first.persisted, first.ended_at),
        (Status::Budget, 10, Cursor::new(10, 0))
    );
    assert_eq!(
        env.cursor_of("s1"),
        (10, 0),
        "the commit was clean at the limit, batches of 4, 4, and 2"
    );
    let mut total = 10;
    let mut runs = 1;
    loop {
        let r = env.run_with(&mut src, cfg.clone(), &mut NoHooks).unwrap();
        total += r.persisted;
        runs += 1;
        if r.status == Status::Completed {
            break;
        }
        assert!(runs < 30);
    }
    assert_eq!(total, 100);
    assert_eq!(env.scalar("select count(*)::text from etl_raw"), "100");
    assert!(
        (10..=11).contains(&runs),
        "about ten runs of ten items: {runs}"
    );
}

#[test]
fn duration_and_byte_budgets_also_stop_a_run() {
    let env = Env::new();
    let mut src = VecSource::numbered("s1", "e", 100);
    let r = env
        .run_with(
            &mut src,
            Config {
                budget: Budget {
                    max_duration: Some(Duration::ZERO),
                    ..Budget::default()
                },
                ..cfg_batch(10)
            },
            &mut NoHooks,
        )
        .unwrap();
    assert_eq!(
        (r.status, r.fetched),
        (Status::Budget, 0),
        "a zero duration budget stops before reading anything"
    );
    let r = env
        .run_with(
            &mut src,
            Config {
                budget: Budget {
                    max_bytes: Some(30),
                    ..Budget::default()
                },
                ..cfg_batch(2)
            },
            &mut NoHooks,
        )
        .unwrap();
    assert_eq!(r.status, Status::Budget);
    assert!(
        r.bytes >= 30 && r.bytes < 60,
        "stopped between batches, just past the limit: {}",
        r.bytes
    );
}

#[test]
fn landed_payloads_are_ciphertext_and_bound_to_their_item() {
    let env = Env::new();
    let mut src = VecSource::numbered("s1", "e", 3);
    env.run(&mut src);
    let all = env.scalar("select string_agg(payload, '|') from etl_raw");
    assert!(
        !all.contains("item-1") && !all.contains("item-2"),
        "no plaintext at rest: {all}"
    );
    let mut conn = env.app();
    assert_eq!(
        read_payload(&mut conn, &env.kms, KEY_ID, "s1", "e", "m2")
            .unwrap()
            .as_deref(),
        Some(&b"item-2"[..])
    );
    assert!(read_payload(&mut conn, &env.kms, KEY_ID, "s1", "e", "nope")
        .unwrap()
        .is_none());
    // Swap two rows' payloads. Reading either must fail, because the context names the item.
    env.admin().batch_execute("update etl_raw a set payload = b.payload from etl_raw b where a.item_id = 'm1' and b.item_id = 'm2'").unwrap();
    assert!(read_payload(&mut conn, &env.kms, KEY_ID, "s1", "e", "m1").is_err());
}

#[test]
fn only_one_runner_works_a_stream_at_a_time() {
    struct Blocker(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);
    impl Hooks for Blocker {
        fn before_commit(&mut self, _b: u32) -> Result<(), String> {
            self.0.send(()).unwrap();
            self.1
                .recv_timeout(Duration::from_secs(30))
                .map_err(|e| e.to_string())
        }
    }
    let env = Env::new();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel();
    let pg = opts(
        &env.pg,
        &env.pg.name("app_rw"),
        "pw",
        &env.pg.name("superfield_app"),
    );
    let kms = env.kms.clone();
    let first = std::thread::spawn(move || {
        let mut conn = Connection::connect(&pg).unwrap();
        let mut src = VecSource::numbered("shared", "e", 5);
        Runner::new(&mut conn, kms, cfg_batch(10)).run(&mut src, &mut Blocker(started_tx, go_rx))
    });
    started_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the first runner is mid-batch");
    let mut src = VecSource::numbered("shared", "e", 5);
    let e = env
        .run_with(&mut src, cfg_batch(10), &mut NoHooks)
        .unwrap_err();
    assert!(matches!(e, EtlError::Locked), "{e}");
    // A different stream is not blocked by it.
    let mut other = VecSource::numbered("other", "e", 2);
    assert_eq!(env.run(&mut other).persisted, 2);
    go_tx.send(()).unwrap();
    let done = first.join().unwrap().unwrap();
    assert_eq!(done.persisted, 5);
    // And once it is finished the stream is free again.
    assert_eq!(env.run(&mut src).persisted, 0);
}

#[test]
fn config_limits_are_checked() {
    let env = Env::new();
    let mut src = VecSource::numbered("s1", "e", 1);
    for bad in [
        Config {
            batch: 0,
            ..Config::new(KEY_ID)
        },
        Config {
            batch: 5001,
            ..Config::new(KEY_ID)
        },
        Config {
            overlap: -1,
            ..Config::new(KEY_ID)
        },
    ] {
        assert!(matches!(
            env.run_with(&mut src, bad, &mut NoHooks),
            Err(EtlError::Config(_))
        ));
    }
}

#[test]
fn a_batch_entirely_behind_the_cursor_changes_no_cursor() {
    let env = Env::new();
    let mut src = VecSource::numbered("s1", "e", 20);
    env.run(&mut src);
    src.items.extend((21..=25).map(|i| {
        Fetched::Ok(Item {
            id: format!("m{i}"),
            cursor: Cursor::new(i, 0),
            payload: b"new".to_vec(),
        })
    }));
    // Overlap 10 with batches of 5: the first two batches (11..15 and 16..20) are wholly behind the committed cursor.
    let r = env
        .run_with(
            &mut src,
            Config {
                overlap: 10,
                ..cfg_batch(5)
            },
            &mut NoHooks,
        )
        .unwrap();
    assert_eq!(
        (r.fetched, r.persisted, r.duplicates, r.batches),
        (15, 5, 10, 3)
    );
    assert_eq!(
        env.scalar(
            "select string_agg(committed_pos::text, ',' order by id) from etl_journal_history"
        ),
        "0,20,25",
        "only the batch that went past the cursor wrote one"
    );
}

#[test]
fn the_database_refuses_to_move_the_cursor_backward_even_if_something_else_moved_it_meanwhile() {
    // Something outside the runner advances the journal between the batch's writes and its cursor update,
    // as a second process would if the stream lock were ever bypassed. The update must fail, not rewind.
    struct Interloper(ConnectOptions);
    impl Hooks for Interloper {
        fn before_commit(&mut self, _b: u32) -> Result<(), String> {
            let mut other = Connection::connect(&self.0).map_err(|e| e.to_string())?;
            other
                .batch_execute("update etl_journal set committed_pos = 999 where source_key = 's1'")
                .map_err(|e| e.to_string())?;
            Ok(())
        }
    }
    let env = Env::new();
    let mut src = VecSource::numbered("s1", "e", 10);
    let e = env
        .run_with(
            &mut src,
            cfg_batch(10),
            &mut Interloper(opts(
                &env.pg,
                USER,
                &env.pg.password,
                &env.pg.name("superfield_app"),
            )),
        )
        .unwrap_err();
    assert!(matches!(e, EtlError::Invariant(_)), "{e}");
    assert_eq!(
        env.cursor_of("s1"),
        (999, 0),
        "the higher cursor stands, the runner did not overwrite it with a lower one"
    );
    assert_eq!(
        env.scalar("select count(*)::text from etl_raw"),
        "0",
        "and the batch was rolled back with the failed cursor update"
    );
}
