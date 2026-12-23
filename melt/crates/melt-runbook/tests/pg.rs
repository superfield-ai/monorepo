//! Runbook records and events in real Postgres: the seed makes the tables, a runbook runs through the engine on the
//! app role, and its receipts, its audit rows, and its `episodes` rows read back.

use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::init::{default_roles, run, InitPlan};
use melt_data::seed::{self, Seed};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runbook::engine::{roots, Attestor, Engine, Outcome, Tee};
use melt_runbook::model::Env;
use melt_runbook::pg::{check_schema, trace_id, EpisodesSink, PgEventSink, PgStore};
use melt_runbook::store::{RecordKind, RecordStore, StoreError};
use melt_runbook::{exemplar, Flow};
use melt_runtime::testpg::{start, TestPg, DATABASE, USER};
use melt_worker::spawn::Limits;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const T0: u64 = 1_800_000_000;
const DIGEST: &str = "sha256:bbbbbbbb";
const APP_DB: &str = "superfield_app";

/// No application tables of its own: the seed brings the framework tables, which hold the runbook tables.
const SEED: Seed = Seed {
    version: 1,
    statements: &[],
};

fn opts(pg: &TestPg, user: &str, pw: &str, db: &str) -> ConnectOptions {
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

fn admin(pg: &TestPg) -> Connection {
    Connection::connect(&opts(pg, USER, &pg.password, APP_DB)).unwrap()
}

fn app_pool(pg: &TestPg) -> Pool {
    Pool::new(opts(pg, "app_rw", "pw", APP_DB), 4)
}

/// Roles and databases, then the seed. The runbook tables come from the seed, not from a numbered migration.
fn setup(pg: &TestPg, with_episodes: bool) {
    let roles = default_roles()
        .into_iter()
        .map(|r| (r, Redacted::new("pw".to_string())))
        .collect();
    run(&InitPlan {
        admin: opts(pg, USER, &pg.password, DATABASE),
        roles,
    })
    .unwrap();
    seed::apply(&mut admin(pg), &SEED).unwrap();
    if with_episodes {
        melt_telemetry::store::apply(&mut admin(pg), "app_rw").unwrap();
    }
}

fn scalar(c: &mut Connection, sql: &str, params: &[Option<&str>]) -> String {
    c.query(sql, params).unwrap().rows[0][0]
        .clone()
        .unwrap_or_default()
}

struct Lab {
    dir: PathBuf,
    kms: Arc<Kms>,
}

impl Lab {
    fn new(tag: &str) -> Lab {
        let dir =
            std::env::temp_dir().join(format!("melt-runbook-pg-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("repo/crates")).unwrap();
        fs::write(dir.join("repo/crates/a.txt"), "one").unwrap();
        fs::write(dir.join("repo/Cargo.lock"), "lock").unwrap();
        Lab {
            dir,
            kms: Arc::new(Kms::new(vec![(1, [7u8; 32])]).unwrap()),
        }
    }

    /// An engine whose records live in Postgres and whose events go to `runbook_events` and `episodes`.
    fn engine<'a>(&self, flow: &'a Flow, env: Env, pool: &Pool) -> Engine<'a> {
        Engine {
            flow,
            node_env: env,
            node_name: format!("{}-node", env.name()),
            digest: DIGEST.to_string(),
            store: Box::new(PgStore::new(pool.clone(), self.kms.clone())),
            roots: roots(&[("app", &self.dir.join("repo"))]),
            sink: Box::new(Tee(vec![
                Box::new(PgEventSink::new(pool.clone())),
                Box::new(EpisodesSink::new(pool.clone())),
            ])),
            clock: Arc::new(|| T0),
            limits: Limits {
                timeout: Duration::from_secs(20),
                max_output: 4096,
            },
            operator: "test-operator".into(),
            // The cutover steps declare `cutover-token`. The node's secret store would put it in the environment.
            process_env: Box::new(|k| match k {
                "CUTOVER_TOKEN" => Some("test-cutover-secret".into()),
                _ => std::env::var(k).ok(),
            }),
        }
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn flow_of_trues() -> Flow {
    let mut f = exemplar("app-upgrade");
    for s in &mut f.steps {
        if s.env.contains_key("MELT_CMD") {
            s.env.insert("MELT_CMD".into(), "true".into());
        }
    }
    f
}

const CI: [&str; 5] = [
    "ci:code-readiness",
    "ci:image-provenance",
    "ci:migration-review",
    "ci:compat-fixtures",
    "ci:rehearse",
];
const STAGE: [&str; 5] = [
    "stage:baseline",
    "stage:backup-restore-proof",
    "stage:preflight-live",
    "stage:rehearse-twin",
    "stage:rehearse-rollback",
];

#[test]
fn a_runbook_run_leaves_its_receipts_audit_rows_and_episodes_in_postgres() {
    let pg = start();
    setup(&pg, true);
    let pool = app_pool(&pg);
    check_schema(&pool).expect("the seed and the episodes schema are in place");
    let lab = Lab::new("run");
    let flow = flow_of_trues();

    for id in CI {
        assert_eq!(
            lab.engine(&flow, Env::Ci, &pool).run_step(id),
            Outcome::Passed,
            "{id}"
        );
    }
    // A second node of another environment reads the first node's receipts from the same database.
    for id in STAGE {
        assert_eq!(
            lab.engine(&flow, Env::Stage, &pool).run_step(id),
            Outcome::Passed,
            "{id}"
        );
    }
    assert_eq!(
        lab.engine(&flow, Env::Stage, &pool)
            .run_step("stage:baseline"),
        Outcome::SkippedByReceipt,
        "a valid receipt in Postgres skips the step"
    );
    let gate = "stage:report";
    assert_eq!(
        lab.engine(&flow, Env::Stage, &pool).run_gate(gate),
        Outcome::Parked
    );
    let alice = Attestor {
        id: "alice".into(),
        human: true,
        scopes: vec![],
    };
    assert_eq!(
        lab.engine(&flow, Env::Stage, &pool)
            .attest(gate, &alice, "reviewed the rehearsal"),
        Outcome::Passed
    );
    assert_eq!(
        lab.engine(&flow, Env::Stage, &pool).run_gate(gate),
        Outcome::Passed
    );

    // The receipt reads back through the store, sealed and whole.
    let store = PgStore::new(pool.clone(), lab.kms.clone());
    let receipt = store
        .get(RecordKind::Completion, &flow.name, DIGEST, "ci:rehearse")
        .unwrap()
        .expect("the receipt is in Postgres");
    assert_eq!(receipt.node, "ci-node");
    assert_eq!(receipt.created_at, T0);
    assert!(
        receipt.depends_hash.is_some(),
        "a receipt step records its dependencies"
    );
    assert_eq!(receipt.expires_at.map(|e| e > T0), Some(true));
    let attestation = store
        .get(RecordKind::Attestation, &flow.name, DIGEST, gate)
        .unwrap()
        .unwrap();
    assert_eq!(attestation.who.as_deref(), Some("alice"));
    assert_eq!(
        attestation.detail.as_deref(),
        Some("reviewed the rehearsal")
    );

    // And as rows, read by the admin with plain SQL.
    let mut a = admin(&pg);
    assert_eq!(
        scalar(
            &mut a,
            "select count(*)::text from runbook_records where runbook = $1 and digest = $2 and kind = 'completion'",
            &[Some(&flow.name), Some(DIGEST)],
        ),
        "11",
        "ten steps and the gate's completion"
    );
    let row = a
        .query(
            "select node, created_at::text, sealed from runbook_records \
             where kind = 'completion' and runbook = $1 and digest = $2 and step = 'ci:rehearse'",
            &[Some(&flow.name), Some(DIGEST)],
        )
        .unwrap()
        .rows;
    assert_eq!(row[0][0].as_deref(), Some("ci-node"));
    assert_eq!(row[0][1].as_deref(), Some(T0.to_string().as_str()));
    assert!(
        !row[0][2].as_deref().unwrap().contains("ci-node"),
        "the stored body is sealed, not plain text"
    );

    // The audit record: every event, as the engine wrote it.
    let events = a
        .query(
            "select event, step, coalesce(outcome, '') from runbook_events where runbook = $1 and digest = $2 order by id",
            &[Some(&flow.name), Some(DIGEST)],
        )
        .unwrap()
        .rows;
    let has = |event: &str, step: &str, outcome: &str| {
        events.iter().any(|r| {
            r[0].as_deref() == Some(event)
                && r[1].as_deref() == Some(step)
                && r[2].as_deref() == Some(outcome)
        })
    };
    assert!(has("step:start", "ci:code-readiness", ""));
    assert!(has("step:end", "ci:rehearse", "passed"));
    assert!(has("step:end", "stage:baseline", "skipped"));
    assert!(has("attest", gate, "attested"));
    let audit_rows = events.len();

    // The same events in anomaly's episodes, one trace for the whole upgrade.
    let trace = trace_id(&flow.name, DIGEST);
    let logs = a
        .query(
            "select body, severity_text, attributes->>'step', attributes->>'operator', resource->>'service.name', \
             time_unix_nano::text from episodes.logs where trace_id = $1 order by id",
            &[Some(&trace)],
        )
        .unwrap()
        .rows;
    assert_eq!(
        logs.len(),
        audit_rows,
        "every audit event is also an episodes row"
    );
    let body = |b: &str| logs.iter().any(|r| r[0].as_deref() == Some(b));
    assert!(body("runbook step:end ci:rehearse passed"));
    assert!(body("runbook step:end stage:baseline skipped"));
    assert!(body("runbook attest stage:report attested"));
    assert!(logs.iter().all(
        |r| r[3].as_deref() == Some("test-operator") && r[4].as_deref() == Some("melt-runbook")
    ));
    let nanos = (T0 * 1_000_000_000).to_string();
    assert!(logs.iter().all(|r| r[5].as_deref() == Some(nanos.as_str())));
    assert!(logs
        .iter()
        .any(|r| r[2].as_deref() == Some("ci:code-readiness")));
}

#[test]
fn a_tampered_row_an_unseeded_database_and_a_missing_episodes_schema_are_refused() {
    let pg = start();
    // Before the seed: no tables, so the runbook command refuses to start.
    {
        let roles = default_roles()
            .into_iter()
            .map(|r| (r, Redacted::new("pw".to_string())))
            .collect();
        run(&InitPlan {
            admin: opts(&pg, USER, &pg.password, DATABASE),
            roles,
        })
        .unwrap();
        let e = check_schema(&app_pool(&pg)).unwrap_err();
        assert!(
            e.contains("runbook_records") && e.contains("run the schema migration"),
            "{e}"
        );
    }
    seed::apply(&mut admin(&pg), &SEED).unwrap();
    let pool = app_pool(&pg);
    let e = check_schema(&pool).unwrap_err();
    assert!(
        e.contains("episodes.logs") && !e.contains("runbook_records"),
        "{e}"
    );

    // Without episodes the event log cannot be written, so a step does not start and leaves no receipt.
    let lab = Lab::new("refuse");
    let flow = flow_of_trues();
    match lab
        .engine(&flow, Env::Ci, &pool)
        .run_step("ci:code-readiness")
    {
        Outcome::Refused(m) => assert!(m.contains("event log"), "{m}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
    let store = PgStore::new(pool.clone(), lab.kms.clone());
    assert!(store
        .get(
            RecordKind::Completion,
            &flow.name,
            DIGEST,
            "ci:code-readiness"
        )
        .unwrap()
        .is_none());

    melt_telemetry::store::apply(&mut admin(&pg), "app_rw").unwrap();
    check_schema(&pool).unwrap();
    for id in CI {
        assert_eq!(
            lab.engine(&flow, Env::Ci, &pool).run_step(id),
            Outcome::Passed,
            "{id}"
        );
    }

    // Move one step's sealed record onto another step: it does not open, and the next environment is refused.
    let mut a = admin(&pg);
    a.query(
        "update runbook_records set sealed = (select sealed from runbook_records where step = 'ci:code-readiness' \
         and kind = 'completion') where step = 'ci:rehearse' and kind = 'completion'",
        &[],
    )
    .unwrap();
    assert!(matches!(
        store.get(RecordKind::Completion, &flow.name, DIGEST, "ci:rehearse"),
        Err(StoreError::Tampered(_))
    ));
    match lab
        .engine(&flow, Env::Stage, &pool)
        .run_step("stage:baseline")
    {
        Outcome::Refused(m) => assert!(m.contains("tampered"), "{m}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
    // A key that is not a record key is refused before any SQL.
    assert!(matches!(
        store.get(
            RecordKind::Completion,
            &flow.name,
            "no spaces",
            "ci:rehearse"
        ),
        Err(StoreError::BadName(_))
    ));
    // Removing a record removes its row, and removing it again is fine.
    store
        .remove(RecordKind::Completion, &flow.name, DIGEST, "ci:rehearse")
        .unwrap();
    store
        .remove(RecordKind::Completion, &flow.name, DIGEST, "ci:rehearse")
        .unwrap();
    assert_eq!(
        scalar(
            &mut a,
            "select count(*)::text from runbook_records where step = 'ci:rehearse'",
            &[]
        ),
        "0"
    );
}
