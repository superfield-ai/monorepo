//! Registry writes on a caller's transaction, against real Postgres: an app row and its encrypted entity commit
//! together, and the write's audit entry is durable if and only if the transaction commits (docs/design/data.md).

use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_data::registry::{Accessor, DataError, Registry};
use melt_data::schema::apply_app;
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use serde_json::json;
use std::sync::Arc;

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
    audit: Arc<AuditLog>,
    reg: Registry,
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
        let mut app_admin =
            Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app")))
                .unwrap();
        apply_app(&mut app_admin).unwrap();
        // The app's own table, beside the registry's. The admin creates it, so the app role gets its default rights.
        app_admin
            .batch_execute("CREATE TABLE IF NOT EXISTS documents (id UUID PRIMARY KEY, entity_id UUID NOT NULL, title TEXT NOT NULL)")
            .unwrap();
        apply_audit(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_audit")))
                .unwrap(),
        )
        .unwrap();
        let kms = Arc::new(Kms::new(vec![(1, [5u8; 32])]).unwrap());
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
            audit.clone(),
        )
        .with_kms(kms);
        reg.register_type(
            &Accessor::system("test"),
            "content",
            &json!({"type": "object", "required": ["body"], "properties": {"body": {"type": "string"}}}),
            &["body"],
            Some("content-key"),
        )
        .unwrap();
        Env { pg, audit, reg }
    }

    /// A connection to the app database as the app role, as a caller holding its own transaction has.
    fn app(&self) -> Connection {
        Connection::connect(&opts(
            &self.pg,
            &self.pg.name("app_rw"),
            "pw",
            &self.pg.name("superfield_app"),
        ))
        .unwrap()
    }

    fn app_admin_count(&self, sql: &str, params: &[Option<&str>]) -> i64 {
        let mut c = Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_app"),
        ))
        .unwrap();
        c.query(sql, params).unwrap().rows[0][0]
            .as_deref()
            .unwrap()
            .parse()
            .unwrap()
    }

    /// `audit_log` rows for `action`, read as the admin, because `audit_w` cannot read.
    fn audit_rows(&self, action: &str) -> Vec<Vec<Option<String>>> {
        let mut c = Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_audit"),
        ))
        .unwrap();
        c.query(
            "select resource_type, resource_id, actor_id, result, justification, outbox_key::text from audit_log where action = $1 order by id",
            &[Some(action)],
        )
        .unwrap()
        .rows
    }
}

fn who() -> Accessor {
    Accessor::worker("ingest-worker", "person-1", Some("scheduled ingest"))
}

#[test]
fn commit_makes_the_app_row_the_entity_and_the_audit_record_durable_together() {
    let env = Env::new();
    let mut app = env.app();
    let doc = uuid_v4();
    let id = app
        .transaction(|tx| -> Result<String, DataError> {
            let id = env
                .reg
                .create_in_tx(tx, &who(), "content", &json!({"body": "secret text"}), None)?;
            tx.query(
                "insert into documents (id, entity_id, title) values ($1::uuid, $2::uuid, 'report')",
                &[Some(&doc), Some(&id)],
            )?;
            Ok(id)
        })
        .unwrap();

    // Both rows are visible after the commit, and the content is stored encrypted.
    assert_eq!(
        env.app_admin_count(
            "select count(*)::text from documents where id = $1::uuid and entity_id = $2::uuid",
            &[Some(&doc), Some(&id)]
        ),
        1
    );
    assert_eq!(
        env.app_admin_count(
            "select count(*)::text from entities where id = $1::uuid and properties->'body' ? '$enc'",
            &[Some(&id)]
        ),
        1
    );

    // The entry was staged with the write, and it reaches the audit database at the drain, once.
    assert_eq!(
        env.app_admin_count("select count(*)::text from audit_outbox", &[]),
        1
    );
    assert!(env.audit_rows("create").is_empty());
    assert_eq!(env.reg.drain_audit_outbox().unwrap(), 1);
    assert_eq!(env.reg.drain_audit_outbox().unwrap(), 0);
    assert_eq!(
        env.app_admin_count("select count(*)::text from audit_outbox", &[]),
        0
    );
    let rows = env.audit_rows("create");
    assert_eq!(rows.len(), 1, "{rows:?}");
    let r = &rows[0];
    assert_eq!(r[0].as_deref(), Some("content"));
    assert_eq!(r[1].as_deref(), Some(id.as_str()));
    assert_eq!(r[2].as_deref(), Some("ingest-worker"));
    assert_eq!(r[3].as_deref(), Some("allowed"));
    assert!(r[5].is_some(), "a drained entry carries its outbox key");
    // The justification was sealed before it was staged, under the drained row's context.
    let sealed = r[4].as_deref().unwrap();
    assert!(!sealed.contains("scheduled ingest"));
    assert_eq!(
        env.audit
            .open_justification(sealed, "create", "ingest-worker", "content", &id)
            .unwrap(),
        "scheduled ingest"
    );

    // The entity reads back through the pooled form, decrypted.
    let got = env.reg.get(&who(), &id).unwrap().unwrap();
    assert_eq!(got.properties, json!({"body": "secret text"}));
}

#[test]
fn an_injected_fault_rolls_back_the_row_the_entity_and_the_audit_record() {
    let env = Env::new();
    let mut app = env.app();
    let doc = uuid_v4();
    let mut created = None;
    let result = app.transaction(|tx| -> Result<(), DataError> {
        let id =
            env.reg
                .create_in_tx(tx, &who(), "content", &json!({"body": "secret text"}), None)?;
        created = Some(id.clone());
        tx.query(
            "insert into documents (id, entity_id, title) values ($1::uuid, $2::uuid, 'report')",
            &[Some(&doc), Some(&id)],
        )?;
        // The injected fault: a statement that fails after both writes.
        tx.query("select 1 / 0", &[])?;
        Ok(())
    });
    assert!(result.is_err(), "the fault must fail the transaction");
    let id = created.expect("the entity was created before the fault");

    assert_eq!(
        env.app_admin_count(
            "select count(*)::text from documents where id = $1::uuid",
            &[Some(&doc)]
        ),
        0,
        "no app row"
    );
    assert_eq!(
        env.app_admin_count(
            "select count(*)::text from entities where id = $1::uuid",
            &[Some(&id)]
        ),
        0,
        "no entity"
    );
    assert_eq!(
        env.app_admin_count("select count(*)::text from audit_outbox", &[]),
        0,
        "nothing staged"
    );
    assert_eq!(env.reg.drain_audit_outbox().unwrap(), 0);
    assert!(
        env.audit_rows("create").is_empty(),
        "no audit record of a write that never committed: {:?}",
        env.audit_rows("create")
    );

    // The connection is usable again, and a retry commits with its one record.
    let id = app
        .transaction(|tx| {
            env.reg
                .create_in_tx(tx, &who(), "content", &json!({"body": "again"}), None)
        })
        .unwrap();
    assert_eq!(env.reg.drain_audit_outbox().unwrap(), 1);
    let rows = env.audit_rows("create");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][1].as_deref(), Some(id.as_str()));
}

#[test]
fn get_in_tx_reads_the_callers_uncommitted_entity_and_audits_the_read_directly() {
    let env = Env::new();
    let mut app = env.app();
    let result = app.transaction(|tx| -> Result<(), DataError> {
        let id = env
            .reg
            .create_in_tx(tx, &who(), "content", &json!({"body": "draft"}), None)?;
        let got = env.reg.get_in_tx(tx, &who(), &id)?.expect("visible in tx");
        assert_eq!(got.properties, json!({"body": "draft"}));
        // Roll back: the read happened anyway, so its record stays.
        tx.query("select 1 / 0", &[])?;
        Ok(())
    });
    assert!(result.is_err());
    let reads = env.audit_rows("read");
    assert_eq!(reads.len(), 1, "{reads:?}");
    assert_eq!(reads[0][3].as_deref(), Some("allowed"));
    assert!(
        reads[0][5].is_none(),
        "a read is written directly, not staged"
    );
    assert!(env.audit_rows("create").is_empty());
}

/// Insert the caller's own row in `tx`.
fn own_row(tx: &mut melt_pg::Transaction<'_>, doc: &str) -> Result<(), DataError> {
    tx.query(
        "insert into documents (id, entity_id, title) values ($1::uuid, $1::uuid, 'mine')",
        &[Some(doc)],
    )?;
    Ok(())
}

fn own_rows(env: &Env, doc: &str) -> i64 {
    env.app_admin_count(
        "select count(*)::text from documents where id = $1::uuid",
        &[Some(doc)],
    )
}

#[test]
fn get_many_in_tx_reads_the_uncommitted_entity_and_its_entry_survives_the_rollback() {
    let env = Env::new();
    let mut app = env.app();
    let result = app.transaction(|tx| -> Result<(), DataError> {
        let id = env
            .reg
            .create_in_tx(tx, &who(), "content", &json!({"body": "draft"}), None)?;
        let got = env.reg.get_many_in_tx(tx, &who(), &[&id])?;
        let entity = got[0].as_ref().unwrap().as_ref().expect("visible in tx");
        assert_eq!(entity.properties, json!({"body": "draft"}));
        tx.query("select 1 / 0", &[])?;
        Ok(())
    });
    assert!(result.is_err());
    let reads = env.audit_rows("read");
    assert_eq!(reads.len(), 1, "{reads:?}");
    assert_eq!(reads[0][3].as_deref(), Some("allowed"));
    assert!(reads[0][5].is_none(), "written directly, not staged");
}

#[test]
fn a_failed_app_statement_in_get_many_in_tx_keeps_the_callers_transaction_from_committing() {
    let env = Env::new();
    let id = env
        .reg
        .create(&who(), "content", &json!({"body": "x"}), None)
        .unwrap();
    Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_app"),
    ))
    .unwrap()
    .batch_execute(&format!(
        "REVOKE SELECT ON entities FROM {role};
         GRANT SELECT (id, type, tenant_id) ON entities TO {role}",
        role = env.pg.name("app_rw")
    ))
    .unwrap();

    let doc = uuid_v4();
    let mut app = env.app();
    let result = app.transaction(|tx| -> Result<(), DataError> {
        own_row(tx, &doc)?;
        let refused = env.reg.get_many_in_tx(tx, &who(), &[&id]);
        assert!(matches!(refused, Err(DataError::Pg(_))), "{refused:?}");
        Ok(())
    });
    assert!(result.is_err(), "Ok from the closure must not commit");
    assert_eq!(own_rows(&env, &doc), 0);
}

#[test]
fn a_refusal_that_runs_no_failing_statement_leaves_the_callers_transaction_usable() {
    let env = Env::new();
    let id = env
        .reg
        .create(&who(), "content", &json!({"body": "x"}), None)
        .unwrap();
    let mut unreachable = opts(
        &env.pg,
        &env.pg.name("audit_w"),
        "pw",
        &env.pg.name("superfield_audit"),
    );
    unreachable.port = 1;
    let blind = Registry::new(
        Pool::new(
            opts(
                &env.pg,
                &env.pg.name("app_rw"),
                "pw",
                &env.pg.name("superfield_app"),
            ),
            1,
        ),
        Arc::new(AuditLog::new(
            Pool::new(unreachable, 1),
            Arc::new(Kms::new(vec![(1, [5u8; 32])]).unwrap()),
        )),
    );
    let mut app = env.app();
    let commits = |app: &mut Connection, call: &dyn Fn(&mut melt_pg::Transaction<'_>)| {
        let doc = uuid_v4();
        app.transaction(|tx| -> Result<(), DataError> {
            own_row(tx, &doc)?;
            call(tx);
            Ok(())
        })
        .unwrap();
        assert_eq!(own_rows(&env, &doc), 1);
    };

    commits(&mut app, &|tx| {
        let refused = env.reg.get_many_in_tx(tx, &who(), &["not-a-uuid"]);
        assert!(matches!(refused, Err(DataError::BadInput(_))));
    });
    commits(&mut app, &|tx| {
        let refused = blind.get_many_in_tx(tx, &who(), &[&id]);
        assert!(matches!(refused, Err(DataError::AuditUnavailable(_))));
    });
    Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_app"),
    ))
    .unwrap()
    .query("update entities set properties = jsonb_set(properties, '{body}', '\"plain\"') where id = $1::uuid", &[Some(&id)])
    .unwrap();
    commits(&mut app, &|tx| {
        let got = env.reg.get_many_in_tx(tx, &who(), &[&id]).unwrap();
        assert!(matches!(got[0], Err(DataError::Corrupt(_))), "{got:?}");
    });
}

fn uuid_v4() -> String {
    uuid::Uuid::new_v4().to_string()
}
