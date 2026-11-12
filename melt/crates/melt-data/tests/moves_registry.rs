//! A data move that seals existing plaintext rows as encrypted registry entities, against real Postgres. Its step runs
//! on the batch's transaction, so a batch's entities, their staged audit entries, and its journal update commit or roll
//! back together (`docs/design/data.md`, "Data moves that write entities").

use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_data::moves::{
    migration_role_sql, migration_role_sql_for, run_tx_until_done, status, Batch, MoveError,
    MoveGrants, State, TxMove,
};
use melt_data::registry::{Accessor, Registry};
use melt_data::seed::{apply, Seed, Stmt};
use melt_pg::{ConnectOptions, Connection, Pool, Transaction};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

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

const SEED: Seed = Seed {
    version: 1,
    statements: &[Stmt::Sql(
        "CREATE TABLE IF NOT EXISTS contacts (id BIGINT PRIMARY KEY, email TEXT, entity_id UUID)",
    )],
};

/// What the step needs besides its transaction: the registry, and who the move acts as.
struct Sealer {
    reg: Registry,
    who: Accessor,
}

struct Env {
    pg: Scope,
    sealer: Sealer,
}

impl Env {
    fn new(rows: i64) -> Env {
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
        apply(&mut admin, &SEED).unwrap();
        admin
            .batch_execute(&format!(
                "INSERT INTO contacts (id, email) SELECT g, 'user' || g || '@example.com' FROM generate_series(1, {rows}) g"
            ))
            .unwrap();
        apply_audit(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_audit")))
                .unwrap(),
        )
        .unwrap();
        let kms = Arc::new(Kms::new(vec![(1, [7u8; 32])]).unwrap());
        let audit = Arc::new(AuditLog::new(
            Pool::new(
                opts(&pg, &pg.name("audit_w"), "pw", &pg.name("superfield_audit")),
                2,
            ),
            kms.clone(),
        ));
        let reg = Registry::new(
            Pool::new(
                opts(&pg, &pg.name("app_rw"), "pw", &pg.name("superfield_app")),
                3,
            ),
            audit,
        )
        .with_kms(kms);
        reg.register_type(
            &Accessor::system("test"),
            "contact",
            &json!({"type": "object", "required": ["email"], "properties": {"email": {"type": "string"}}}),
            &["email"],
            Some("contact-key"),
        )
        .unwrap();
        Env {
            pg,
            sealer: Sealer {
                reg,
                who: Accessor::system("data-move"),
            },
        }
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

    fn app_count(&self, sql: &str) -> i64 {
        self.admin().query(sql, &[]).unwrap().rows[0][0]
            .as_deref()
            .unwrap()
            .parse()
            .unwrap()
    }

    fn audit_creates(&self) -> i64 {
        let mut c = Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_audit"),
        ))
        .unwrap();
        c.query(
            "select count(*)::text from audit_log where action = 'create' and resource_type = 'contact'",
            &[],
        )
        .unwrap()
        .rows[0][0]
            .as_deref()
            .unwrap()
            .parse()
            .unwrap()
    }

    /// Create a migration role from `sql` and connect as it.
    fn role(&self, stem: &str, sql: impl Fn(&str) -> Vec<String>) -> Connection {
        let name = self.pg.name(stem);
        let mut admin = self.admin();
        for s in sql(&name) {
            admin.batch_execute(&s).unwrap();
        }
        // The cluster refuses connections by default. Letting the role in is the operator's step, not the role SQL's.
        admin
            .batch_execute(&format!(
                "GRANT CONNECT ON DATABASE {} TO {name}",
                self.pg.name("superfield_app")
            ))
            .unwrap();
        Connection::connect(&opts(
            &self.pg,
            &name,
            "pw-mig",
            &self.pg.name("superfield_app"),
        ))
        .unwrap()
    }
}

/// Seal the next `limit` plaintext contacts after the cursor as `contact` entities, and mark each row moved by
/// pointing it at its entity and clearing the plaintext. Idempotent: it selects only rows not yet moved.
fn seal(
    tx: &mut Transaction<'_>,
    ctx: &Sealer,
    cursor: Option<&str>,
    limit: usize,
) -> Result<Batch, String> {
    let rows = tx
        .query(
            "select id::text as k, email from contacts where id > $1::bigint and entity_id is null order by contacts.id limit $2::int",
            &[Some(cursor.unwrap_or("0")), Some(&limit.to_string())],
        )
        .map_err(|e| e.to_string())?
        .rows;
    let mut last = None;
    for row in &rows {
        let (id, email) = (row[0].clone().unwrap(), row[1].clone().unwrap());
        let entity = ctx
            .reg
            .create_in_tx(tx, &ctx.who, "contact", &json!({ "email": email }), None)
            .map_err(|e| e.to_string())?;
        tx.query(
            "update contacts set entity_id = $2::uuid, email = null where id = $1::bigint",
            &[Some(&id), Some(&entity)],
        )
        .map_err(|e| e.to_string())?;
        last = Some(id);
    }
    Ok(Batch {
        rows: rows.len() as u64,
        next_cursor: if rows.len() == limit { last } else { None },
    })
}

const SEAL: TxMove<Sealer> = TxMove {
    id: "001_seal_contacts",
    schema_version: 1,
    batch_size: 10,
    step: seal,
};

/// Seals its batch, then fails after the entities and their audit entries are written.
fn seal_then_fail(
    tx: &mut Transaction<'_>,
    ctx: &Sealer,
    cursor: Option<&str>,
    limit: usize,
) -> Result<Batch, String> {
    seal(tx, ctx, cursor, limit)?;
    Err("injected fault after sealing".into())
}

#[test]
fn a_move_seals_every_row_as_one_entity_with_one_audit_entry_and_a_rerun_creates_none() {
    let env = Env::new(25);
    let mut c = env.admin();

    let done = run_tx_until_done(&mut c, &SEAL, &env.sealer, Duration::ZERO, None).unwrap();
    assert_eq!(
        (done.state, done.rows_done, done.batches),
        (State::Done, 25, 3)
    );
    assert_eq!(
        env.app_count("select count(*)::text from entities where type = 'contact'"),
        25
    );
    assert_eq!(
        env.app_count(
            "select count(*)::text from contacts c join entities e on e.id = c.entity_id where c.email is null"
        ),
        25,
        "every row points at its own entity and holds no plaintext"
    );
    assert_eq!(
        env.app_count("select count(distinct entity_id)::text from contacts"),
        25
    );
    // The stored property is sealed, and the registry opens it again.
    assert_eq!(
        env.app_count("select count(*)::text from entities where properties->'email' ? '$enc'"),
        25
    );
    let one = env
        .admin()
        .query("select entity_id::text from contacts where id = 7", &[])
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    let got = env.sealer.reg.get(&env.sealer.who, &one).unwrap().unwrap();
    assert_eq!(got.properties, json!({"email": "user7@example.com"}));

    assert_eq!(env.app_count("select count(*)::text from audit_outbox"), 25);
    assert_eq!(env.sealer.reg.drain_audit_outbox().unwrap(), 25);
    assert_eq!(env.audit_creates(), 25);
    assert_eq!(env.app_count("select count(*)::text from audit_outbox"), 0);

    // A done move does nothing, and a fresh run of the same step finds nothing left to seal.
    run_tx_until_done(&mut c, &SEAL, &env.sealer, Duration::ZERO, None).unwrap();
    let again = TxMove {
        id: "002_seal_contacts_again",
        ..SEAL
    };
    let p = run_tx_until_done(&mut c, &again, &env.sealer, Duration::ZERO, None).unwrap();
    assert_eq!((p.state, p.rows_done), (State::Done, 0));
    assert_eq!(
        env.app_count("select count(*)::text from entities where type = 'contact'"),
        25
    );
    assert_eq!(env.app_count("select count(*)::text from audit_outbox"), 0);
}

#[test]
fn a_step_that_fails_after_sealing_leaves_no_entity_no_staged_entry_and_a_failed_journal() {
    let env = Env::new(5);
    let mut c = env.admin();
    let failing = TxMove {
        step: seal_then_fail,
        ..SEAL
    };

    let err = run_tx_until_done(&mut c, &failing, &env.sealer, Duration::ZERO, None).unwrap_err();
    assert!(
        matches!(
            err,
            MoveError::StepFailed {
                id: "001_seal_contacts",
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(
        env.app_count("select count(*)::text from entities"),
        0,
        "no orphan entity"
    );
    assert_eq!(env.app_count("select count(*)::text from audit_outbox"), 0);
    assert_eq!(
        env.app_count(
            "select count(*)::text from contacts where entity_id is null and email is not null"
        ),
        5,
        "the rows are untouched"
    );
    let j = &status(&mut c).unwrap()[0];
    assert_eq!(
        (j.state.clone(), j.rows_done, j.batches, j.cursor.as_deref()),
        (State::Failed, 0, 0, None)
    );
    assert_eq!(j.error.as_deref(), Some("injected fault after sealing"));
    assert_eq!(env.sealer.reg.drain_audit_outbox().unwrap(), 0);
    assert_eq!(env.audit_creates(), 0);

    // The connection is usable, and the real step then completes the move.
    let p = run_tx_until_done(&mut c, &SEAL, &env.sealer, Duration::ZERO, None).unwrap();
    assert_eq!((p.state, p.rows_done, p.error), (State::Done, 5, None));
}

#[test]
fn the_migration_role_runs_the_move_only_with_its_named_registry_grants() {
    let env = Env::new(12);
    let pw = Redacted::new("pw-mig".to_string());

    // Without the registry grants Postgres refuses the step, and nothing is written.
    let mut narrow = env.role("mig_narrow", |name| {
        migration_role_sql(name, &pw, "2099-01-01 00:00:00+00", &["contacts"]).unwrap()
    });
    let err = run_tx_until_done(&mut narrow, &SEAL, &env.sealer, Duration::ZERO, None).unwrap_err();
    match &err {
        MoveError::StepFailed { reason, .. } => {
            assert!(reason.contains("permission denied"), "{reason}")
        }
        other => panic!("expected a refused step, got {other}"),
    }
    assert_eq!(env.app_count("select count(*)::text from entities"), 0);
    assert_eq!(status(&mut env.admin()).unwrap()[0].state, State::Failed);

    // With them, the same move runs to the end.
    let grants = MoveGrants {
        update: &["contacts"],
        ..MoveGrants::REGISTRY_CREATE
    };
    let mut worker = env.role("mig_reg", |name| {
        migration_role_sql_for(name, &pw, "2099-01-01 00:00:00+00", &grants).unwrap()
    });
    let p = run_tx_until_done(&mut worker, &SEAL, &env.sealer, Duration::ZERO, None).unwrap();
    assert_eq!((p.state, p.rows_done), (State::Done, 12));
    assert_eq!(env.app_count("select count(*)::text from entities"), 12);
    assert_eq!(env.sealer.reg.drain_audit_outbox().unwrap(), 12);

    // It still cannot delete, read what it was not granted, or change the schema.
    assert!(worker.batch_execute("DELETE FROM entities").is_err());
    assert!(worker
        .batch_execute("SELECT count(*) FROM entities")
        .is_err());
    assert!(worker
        .batch_execute("SELECT count(*) FROM audit_outbox")
        .is_err());
    assert!(worker
        .batch_execute("UPDATE entities SET version = 2")
        .is_err());
    assert!(worker
        .batch_execute("CREATE TABLE sneaky (id INT)")
        .is_err());
    assert!(worker
        .batch_execute("ALTER TABLE contacts ADD COLUMN x INT")
        .is_err());
}
