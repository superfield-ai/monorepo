//! The CSV source through the runner into real Postgres: counts reconcile, and a second load changes nothing.

use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::init::{default_roles, run, InitPlan};
use melt_etl::csv::{Column, ColumnKind, CsvSource, Template};
use melt_etl::reconcile::{check_run, quarantined, read_payload};
use melt_etl::store::apply;
use melt_etl::{Config, NoHooks, Report, Runner, Status};
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{start, TestPg, DATABASE, USER};
use std::sync::Arc;
use std::time::Duration;

const KEY_ID: &str = "etl-raw";

fn opts(pg: &TestPg, user: &str, pw: &str, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: user.into(),
        password: Redacted::new(pw.into()),
        database: db.into(),
        timeout: Some(Duration::from_secs(30)),
        statement_timeout: None,
    }
}

struct Env {
    pg: TestPg,
    kms: Arc<Kms>,
}

impl Env {
    fn new() -> Env {
        let pg = start();
        let roles = default_roles()
            .into_iter()
            .map(|r| (r, Redacted::new("pw".to_string())))
            .collect();
        run(&InitPlan {
            admin: opts(&pg, USER, &pg.password, DATABASE),
            roles,
        })
        .unwrap();
        apply(&mut Connection::connect(&opts(&pg, USER, &pg.password, "superfield_app")).unwrap())
            .unwrap();
        Env {
            pg,
            kms: Arc::new(Kms::new(vec![(1, [9u8; 32])]).unwrap()),
        }
    }

    fn app(&self) -> Connection {
        Connection::connect(&opts(&self.pg, "app_rw", "pw", "superfield_app")).unwrap()
    }

    fn admin(&self) -> Connection {
        Connection::connect(&opts(&self.pg, USER, &self.pg.password, "superfield_app")).unwrap()
    }

    fn load(&self, src: &mut CsvSource) -> Report {
        let mut conn = self.app();
        Runner::new(&mut conn, self.kms.clone(), Config::new(KEY_ID))
            .run(src, &mut NoHooks)
            .unwrap()
    }

    fn rows(&self, sql: &str) -> Vec<Vec<String>> {
        self.admin()
            .query(sql, &[])
            .unwrap()
            .rows
            .into_iter()
            .map(|r| r.into_iter().map(|c| c.unwrap_or_default()).collect())
            .collect()
    }
}

fn template() -> Template {
    Template::new(
        "receiving-lines",
        vec![
            Column::new("po", ColumnKind::Text, true),
            Column::new("qty", ColumnKind::Integer, true),
            Column::new("price", ColumnKind::Decimal, false),
            Column::new("due", ColumnKind::Date, false),
        ],
    )
}

const FILE: &[u8] = b"po,qty,price,due\n\
PO-1,5,1.50,2026-01-02\n\
PO-2,x,,\n\
,3,,\n\
PO-4,1\n\
PO-5, 7 ,9.99,2026-02-30\n\
\"PO,6\",2,,2026-03-01\n\
PO-7,4,,\n";

#[test]
fn every_row_is_stored_or_quarantined_with_a_reason_and_the_counts_reconcile() {
    let env = Env::new();
    let mut src = CsvSource::new("lines.csv", &template(), FILE).unwrap();
    let c = src.counts();
    assert_eq!((c.rows, c.good, c.bad), (7, 3, 4));
    let r = env.load(&mut src);
    assert_eq!(r.status, Status::Completed);
    // Source rows == stored + quarantined, and the run ledger says the same.
    assert_eq!(
        (r.persisted, r.quarantined, r.duplicates),
        (c.good, c.bad, 0)
    );
    assert_eq!(r.fetched, c.rows);
    let mut conn = env.app();
    assert!(check_run(&mut conn, &r.run_id).unwrap().counts_add_up);
    assert_eq!(env.rows("select count(*)::text from etl_raw")[0][0], "3");
    assert_eq!(
        env.rows("select count(*)::text from etl_quarantine")[0][0],
        "4"
    );
    let key = "csv:receiving-lines:lines.csv";
    let q: Vec<(String, String)> = quarantined(&mut conn, key)
        .unwrap()
        .into_iter()
        .map(|q| (q.item_id, q.reason))
        .collect();
    assert_eq!(
        q,
        [
            (
                "row-2".to_string(),
                "column qty: \"x\" is not a valid integer".to_string()
            ),
            (
                "row-3".to_string(),
                "column po: required value is empty".to_string()
            ),
            (
                "row-4".to_string(),
                "expected 4 columns, found 2".to_string()
            ),
            (
                "row-5".to_string(),
                "column due: \"2026-02-30\" is not a valid date".to_string()
            ),
        ]
    );
    assert_eq!(
        read_payload(&mut conn, &env.kms, KEY_ID, key, &r.epoch, "row-5").unwrap(),
        None,
        "a quarantined row is not in the raw table"
    );
    let p = read_payload(&mut conn, &env.kms, KEY_ID, key, &r.epoch, "row-6")
        .unwrap()
        .unwrap();
    assert_eq!(p, b"\"PO,6\",2,,2026-03-01");
}

#[test]
fn loading_the_same_file_twice_gives_identical_rows() {
    let env = Env::new();
    let dump = |env: &Env| {
        (
            env.rows("select item_id, cursor_pos::text, payload from etl_raw order by item_id"),
            env.rows("select item_id, reason, raw from etl_quarantine order by item_id"),
        )
    };
    let first = env.load(&mut CsvSource::new("lines.csv", &template(), FILE).unwrap());
    let before = dump(&env);
    let second = env.load(&mut CsvSource::new("lines.csv", &template(), FILE).unwrap());
    assert_eq!(
        (second.fetched, second.persisted, second.quarantined),
        (0, 0, 0)
    );
    assert_eq!(second.epoch, first.epoch);
    assert_eq!(dump(&env), before);
    // Even with the cursor rewound, the sink absorbs every row: same rows, no new ones.
    env.admin()
        .batch_execute("update etl_journal set committed_pos = 0")
        .unwrap();
    let third = env.load(&mut CsvSource::new("lines.csv", &template(), FILE).unwrap());
    assert_eq!(
        (third.persisted, third.quarantined, third.duplicates),
        (0, 0, 7)
    );
    assert_eq!(dump(&env), before);
}

#[test]
fn a_changed_file_opens_a_new_epoch_and_keeps_the_old_rows() {
    let env = Env::new();
    let a = env.load(&mut CsvSource::new("lines.csv", &template(), FILE).unwrap());
    let changed = b"po,qty,price,due\nPO-1,9,,\n";
    let b = env.load(&mut CsvSource::new("lines.csv", &template(), changed).unwrap());
    assert_ne!(a.epoch, b.epoch);
    assert!(b.epoch_rolled_over);
    assert_eq!(env.rows("select count(*)::text from etl_raw")[0][0], "4");
}
