//! Audit-first access against real Postgres: the entry exists before the data is touched, and if it
//! cannot be written the access is refused.

use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditError, AuditLog, AuditStager};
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
        apply_app(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app")))
                .unwrap(),
        )
        .unwrap();
        apply_audit(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_audit")))
                .unwrap(),
        )
        .unwrap();
        let kms = Arc::new(Kms::new(vec![(1, [8u8; 32])]).unwrap());
        let audit = Arc::new(AuditLog::new(
            Pool::new(
                opts(&pg, &pg.name("audit_w"), "pw", &pg.name("superfield_audit")),
                2,
            ),
            kms,
        ));
        Env { pg, audit }
    }

    fn registry(&self, audit: Arc<AuditLog>) -> Registry {
        Registry::new(
            Pool::new(
                opts(
                    &self.pg,
                    &self.pg.name("app_rw"),
                    "pw",
                    &self.pg.name("superfield_app"),
                ),
                3,
            ),
            audit,
        )
    }

    /// Audit rows as the admin sees them: (action, actor_id, actor_kind, resource_type, result).
    fn audit_rows(&self) -> Vec<Vec<Option<String>>> {
        let mut c = Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_audit"),
        ))
        .unwrap();
        c.query("select action, actor_id, actor_kind, resource_type, result, resource_id from audit_log order by id", &[]).unwrap().rows
    }

    fn app_admin(&self) -> Connection {
        Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_app"),
        ))
        .unwrap()
    }
}

fn analyst() -> Accessor {
    Accessor::user("analyst-7", Some("quarterly review of churned accounts"))
}

/// An audit log whose store is unreachable.
fn broken_audit(env: &Env) -> Arc<AuditLog> {
    let mut o = opts(
        &env.pg,
        &env.pg.name("audit_w"),
        "pw",
        &env.pg.name("superfield_audit"),
    );
    o.port = 1;
    Arc::new(AuditLog::new(
        Pool::new(o, 1),
        Arc::new(Kms::new(vec![(1, [8u8; 32])]).unwrap()),
    ))
}

#[test]
fn every_access_is_recorded_before_it_returns() {
    let env = Env::new();
    let reg = env.registry(env.audit.clone());
    reg.register_type(
        &Accessor::system("schema-test"),
        "note",
        &json!({"type":"object"}),
        &[],
        None,
    )
    .unwrap();
    let id = reg
        .create(&analyst(), "note", &json!({"t":"x"}), None)
        .unwrap();
    reg.get(&analyst(), &id).unwrap().unwrap();
    assert!(reg
        .update(&Accessor::agent("bot-1", None), &id, &json!({"t":"y"}), 1)
        .unwrap());
    reg.reencrypt_stale(&Accessor::system("rotation"), "note")
        .unwrap();

    let rows = env.audit_rows();
    let summary: Vec<(String, String, String, String, String)> = rows
        .iter()
        .map(|r| {
            (
                r[0].clone().unwrap(),
                r[1].clone().unwrap(),
                r[2].clone().unwrap(),
                r[3].clone().unwrap(),
                r[4].clone().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        summary[1..4],
        [
            (
                "create".into(),
                "analyst-7".into(),
                "user".into(),
                "note".into(),
                "allowed".into()
            ),
            (
                "read".into(),
                "analyst-7".into(),
                "user".into(),
                "note".into(),
                "allowed".into()
            ),
            (
                "update".into(),
                "bot-1".into(),
                "agent".into(),
                "note".into(),
                "allowed".into()
            ),
        ]
    );
    assert_eq!(
        rows[1][5].as_deref(),
        Some(id.as_str()),
        "the entry names the resource"
    );
    // reencrypt_stale on a type with nothing sensitive does no work and writes no entry.
    assert_eq!(summary.len(), 4);
}

#[test]
fn justifications_are_encrypted_in_the_audit_store() {
    let env = Env::new();
    let reg = env.registry(env.audit.clone());
    reg.register_type(
        &Accessor::system("schema-test"),
        "note",
        &json!({"type":"object"}),
        &[],
        None,
    )
    .unwrap();
    let id = reg.create(&analyst(), "note", &json!({}), None).unwrap();
    reg.get(&analyst(), &id).unwrap();

    let mut c = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_audit"),
    ))
    .unwrap();
    let all = c
        .query(
            "select string_agg(coalesce(justification, ''), '|') from audit_log",
            &[],
        )
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    assert!(
        !all.contains("quarterly review") && !all.contains("churned"),
        "no plaintext reason at rest: {all}"
    );
    let row = c
        .query(
            "select justification, action, actor_id, resource_type, resource_id from audit_log where action = 'read'",
            &[],
        )
        .unwrap()
        .rows[0]
        .clone();
    let stored = row[0].clone().unwrap();
    let field = |i: usize| row[i].clone().unwrap();
    assert_eq!(
        env.audit
            .open_justification(&stored, &field(1), &field(2), &field(3), &field(4))
            .unwrap(),
        "quarterly review of churned accounts"
    );
    // A justification copied onto another row does not open there: the row is part of what was sealed.
    for (action, actor, resource_type, resource_id) in [
        ("update", field(2), field(3), field(4)),
        ("read", "someone-else".to_string(), field(3), field(4)),
        ("read", field(2), "other-type".to_string(), field(4)),
        ("read", field(2), field(3), "another-id".to_string()),
    ] {
        assert!(
            env.audit
                .open_justification(&stored, action, &actor, &resource_type, &resource_id)
                .is_err(),
            "{action} {actor} {resource_type} {resource_id}"
        );
    }
}

#[test]
fn if_the_audit_store_is_down_access_is_refused_and_nothing_happens() {
    let env = Env::new();
    let good = env.registry(env.audit.clone());
    good.register_type(
        &Accessor::system("schema-test"),
        "note",
        &json!({"type":"object"}),
        &[],
        None,
    )
    .unwrap();
    let id = good
        .create(&analyst(), "note", &json!({"t":"original"}), None)
        .unwrap();
    let rows_before = env.audit_rows().len();

    let blind = env.registry(broken_audit(&env));
    assert!(
        matches!(
            blind.get(&analyst(), &id),
            Err(DataError::AuditUnavailable(_))
        ),
        "read refused"
    );
    assert!(
        matches!(
            blind.create(&analyst(), "note", &json!({"t":"new"}), None),
            Err(DataError::AuditUnavailable(_))
        ),
        "create refused"
    );
    assert!(
        matches!(
            blind.update(&analyst(), &id, &json!({"t":"changed"}), 1),
            Err(DataError::AuditUnavailable(_))
        ),
        "update refused"
    );

    // Nothing was created or changed, and no audit row appeared from the failed attempts.
    let mut app = env.app_admin();
    assert_eq!(
        app.query("select count(*)::int from entities", &[])
            .unwrap()
            .rows[0][0]
            .as_deref(),
        Some("1")
    );
    assert_eq!(
        app.query("select properties->>'t', version::text from entities", &[])
            .unwrap()
            .rows[0],
        vec![Some("original".into()), Some("1".into())]
    );
    assert_eq!(env.audit_rows().len(), rows_before);
}

#[test]
fn probing_for_ids_leaves_a_denied_trace() {
    let env = Env::new();
    let reg = env.registry(env.audit.clone());
    let ghost = "00000000-0000-0000-0000-000000000001";
    assert!(reg.get(&analyst(), ghost).unwrap().is_none());
    let rows = env.audit_rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (
            rows[0][0].as_deref(),
            rows[0][3].as_deref(),
            rows[0][4].as_deref(),
            rows[0][5].as_deref()
        ),
        (Some("read"), Some("unknown"), Some("denied"), Some(ghost))
    );
}

#[test]
fn the_entry_exists_even_when_the_read_itself_then_fails() {
    let env = Env::new();
    let kms = Arc::new(Kms::new(vec![(1, [5u8; 32])]).unwrap());
    let reg = env.registry(env.audit.clone()).with_kms(kms);
    reg.register_type(
        &Accessor::system("schema-test"),
        "person",
        &json!({"type":"object"}),
        &["ssn"],
        Some("key-person"),
    )
    .unwrap();
    let id = reg
        .create(&analyst(), "person", &json!({"ssn":"x"}), None)
        .unwrap();
    env.app_admin().query("update entities set properties = jsonb_set(properties, '{ssn}', '\"plain\"') where id = $1::uuid", &[Some(&id)]).unwrap();
    assert!(matches!(
        reg.get(&analyst(), &id),
        Err(DataError::Corrupt(_))
    ));
    let reads: Vec<_> = env
        .audit_rows()
        .into_iter()
        .filter(|r| r[0].as_deref() == Some("read"))
        .collect();
    assert_eq!(reads.len(), 1, "the failed read was audited first");
}

#[test]
fn the_audit_role_cannot_read_edit_or_erase_its_own_log() {
    let env = Env::new();
    let reg = env.registry(env.audit.clone());
    reg.register_type(
        &Accessor::system("schema-test"),
        "note",
        &json!({"type":"object"}),
        &[],
        None,
    )
    .unwrap();
    reg.create(&analyst(), "note", &json!({}), None).unwrap();
    let mut w = Connection::connect(&opts(
        &env.pg,
        &env.pg.name("audit_w"),
        "pw",
        &env.pg.name("superfield_audit"),
    ))
    .unwrap();
    for sql in [
        "select * from audit_log",
        "update audit_log set actor_id = 'someone-else'",
        "delete from audit_log",
        "truncate audit_log",
        "drop table audit_log",
    ] {
        assert_eq!(
            w.query(sql, &[]).err().unwrap().sqlstate(),
            Some("42501"),
            "{sql}"
        );
    }
    assert_eq!(env.audit_rows().len(), 2, "the log is intact");
}

#[test]
fn a_worker_acting_for_a_person_records_both() {
    let env = Env::new();
    let reg = env.registry(env.audit.clone());
    reg.register_type(
        &Accessor::system("schema-test"),
        "note",
        &json!({"type":"object"}),
        &[],
        None,
    )
    .unwrap();
    let worker = Accessor::worker("worker-3", "user-9", Some("nightly export"));
    let id = reg.create(&worker, "note", &json!({}), None).unwrap();
    reg.get(&worker, &id).unwrap();
    reg.get(&Accessor::user("user-9", None), &id).unwrap();

    let mut c = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_audit"),
    ))
    .unwrap();
    let rows = c
        .query(
            "select action, actor_id, actor_kind, on_behalf_of from audit_log order by id",
            &[],
        )
        .unwrap()
        .rows;
    let text = |r: &Vec<Option<String>>| -> Vec<String> {
        r.iter()
            .map(|c| c.clone().unwrap_or_else(|| "-".into()))
            .collect()
    };
    assert_eq!(text(&rows[1]), ["create", "worker-3", "worker", "user-9"]);
    assert_eq!(text(&rows[2]), ["read", "worker-3", "worker", "user-9"]);
    assert_eq!(
        text(&rows[3]),
        ["read", "user-9", "user", "-"],
        "a person acting for themselves has no on_behalf_of"
    );
}

/// The read is audited before the properties are fetched. The app role is limited to the columns the lookup
/// needs, so a registry that fetched first would fail with a permission error instead of an audit refusal.
#[test]
fn the_audit_entry_is_written_before_any_property_is_fetched() {
    let env = Env::new();
    let good = env.registry(env.audit.clone());
    good.register_type(
        &Accessor::system("schema-test"),
        "note",
        &json!({"type":"object"}),
        &[],
        None,
    )
    .unwrap();
    let id = good
        .create(&analyst(), "note", &json!({"t":"secret"}), None)
        .unwrap();

    let mut admin = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_app"),
    ))
    .unwrap();
    admin
        .batch_execute(&format!(
            "REVOKE SELECT ON entities FROM {role};
             GRANT SELECT (id, type, tenant_id) ON entities TO {role}",
            role = env.pg.name("app_rw")
        ))
        .unwrap();

    let blind = env.registry(broken_audit(&env));
    match blind.get(&analyst(), &id) {
        Err(DataError::AuditUnavailable(_)) => {}
        other => panic!("the audit must come first, got {other:?}"),
    }
    // With the audit working, the same read now reaches the fetch and is refused by the database.
    assert!(matches!(good.get(&analyst(), &id), Err(DataError::Pg(_))));
}

#[test]
fn a_missing_id_is_not_found_and_one_tenants_entity_reads_as_missing_to_another() {
    let env = Env::new();
    let reg = env.registry(env.audit.clone());
    reg.register_type(
        &Accessor::system("schema-test"),
        "note",
        &json!({"type":"object"}),
        &[],
        None,
    )
    .unwrap();
    let tenant_a = "00000000-0000-0000-0000-00000000000a";
    let tenant_b = "00000000-0000-0000-0000-00000000000b";
    let id = reg
        .create(&analyst(), "note", &json!({"t":"a's"}), Some(tenant_a))
        .unwrap();

    // The entity records its tenant, and the owner reads and updates it.
    let own = reg
        .get_in_tenant(&analyst(), tenant_a, &id)
        .unwrap()
        .unwrap();
    assert_eq!(own.tenant_id.as_deref(), Some(tenant_a));
    assert_eq!(
        reg.get(&analyst(), &id)
            .unwrap()
            .unwrap()
            .tenant_id
            .as_deref(),
        Some(tenant_a)
    );
    assert!(reg
        .update_in_tenant(&analyst(), tenant_a, &id, &json!({"t":"changed"}), 1)
        .unwrap());

    // Another tenant sees nothing, and cannot change it. The probe is audited as denied.
    let denied_before = env
        .audit_rows()
        .iter()
        .filter(|r| r[4].as_deref() == Some("denied"))
        .count();
    assert!(reg
        .get_in_tenant(&analyst(), tenant_b, &id)
        .unwrap()
        .is_none());
    assert!(matches!(
        reg.update_in_tenant(&analyst(), tenant_b, &id, &json!({"t":"stolen"}), 2),
        Err(DataError::NotFound)
    ));
    let denied_after = env
        .audit_rows()
        .iter()
        .filter(|r| r[4].as_deref() == Some("denied"))
        .count();
    assert_eq!(
        denied_after,
        denied_before + 1,
        "the read probe leaves a denied entry"
    );
    let still = reg.get(&analyst(), &id).unwrap().unwrap();
    assert_eq!(still.properties, json!({"t":"changed"}));

    // A missing id is NotFound for an update, and not an unknown type.
    assert!(matches!(
        reg.update(
            &analyst(),
            "00000000-0000-0000-0000-0000000000ff",
            &json!({}),
            1
        ),
        Err(DataError::NotFound)
    ));
    assert!(matches!(
        reg.get_in_tenant(&analyst(), "not-a-uuid", &id),
        Err(DataError::BadInput(_))
    ));
}

#[test]
fn structured_detail_is_stored_in_the_clear_and_queryable() {
    use melt_core::{ActorKind, AuditEntry, AuditResult};
    let env = Env::new();
    let entry = |action: &str| AuditEntry {
        action: action.into(),
        actor_id: "agent-1".into(),
        actor_kind: ActorKind::Agent,
        resource_type: "git_repository".into(),
        resource_id: "acme/app".into(),
        result: AuditResult::Allowed,
        justification: None,
        on_behalf_of: None,
    };
    env.audit
        .record_with_detail(
            &entry("git.push"),
            Some(&json!({"refs": [{"ref": "refs/heads/main", "new": "abc"}]})),
        )
        .unwrap();
    env.audit.record(&entry("git.fetch")).unwrap();
    let mut c = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_audit"),
    ))
    .unwrap();
    let rows = c
        .query(
            "select action, detail -> 'refs' -> 0 ->> 'ref', detail::text from audit_log order by id",
            &[],
        )
        .unwrap()
        .rows;
    assert_eq!(rows[0][0].as_deref(), Some("git.push"));
    assert_eq!(rows[0][1].as_deref(), Some("refs/heads/main"));
    assert_eq!(rows[1][0].as_deref(), Some("git.fetch"));
    assert_eq!(rows[1][2], None, "an entry without detail stores null");
}

/// The app role's connection to the app database: all a keyless operator command holds.
fn app_role(env: &Env) -> Connection {
    Connection::connect(&opts(
        &env.pg,
        &env.pg.name("app_rw"),
        "pw",
        &env.pg.name("superfield_app"),
    ))
    .unwrap()
}

fn operator_entry(justification: Option<&str>) -> melt_core::AuditEntry {
    use melt_core::{ActorKind, AuditEntry, AuditResult};
    AuditEntry {
        action: "user.disable".into(),
        actor_id: "operator-2".into(),
        actor_kind: ActorKind::User,
        resource_type: "user".into(),
        resource_id: "user-41".into(),
        result: AuditResult::Allowed,
        justification: justification.map(String::from),
        on_behalf_of: Some("tenant-admin-9".into()),
    }
}

fn outbox_count(env: &Env) -> String {
    env.app_admin()
        .query("select count(*)::text from audit_outbox", &[])
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap()
}

#[test]
fn a_keyless_stager_entry_committed_is_drained_once_unchanged() {
    let env = Env::new();
    let mut app = app_role(&env);
    app.transaction(|tx| -> Result<(), AuditError> {
        AuditStager::new().stage(
            tx,
            &operator_entry(None),
            Some(&json!({"reason_code": "offboarding"})),
        )
    })
    .unwrap();
    let key = env
        .app_admin()
        .query("select key::text from audit_outbox", &[])
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();

    assert_eq!(env.audit.drain_outbox(&mut app).unwrap(), 1);
    assert_eq!(
        env.audit.drain_outbox(&mut app).unwrap(),
        0,
        "a second drain moves nothing"
    );
    assert_eq!(outbox_count(&env), "0");

    let mut c = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_audit"),
    ))
    .unwrap();
    let rows = c
        .query(
            "select action, actor_id, actor_kind, resource_type, resource_id, result, justification, on_behalf_of, detail->>'reason_code', outbox_key::text from audit_log",
            &[],
        )
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0],
        vec![
            Some("user.disable".into()),
            Some("operator-2".into()),
            Some("user".into()),
            Some("user".into()),
            Some("user-41".into()),
            Some("allowed".into()),
            None,
            Some("tenant-admin-9".into()),
            Some("offboarding".into()),
            Some(key),
        ]
    );
}

#[test]
fn a_keyless_stager_entry_rolled_back_leaves_no_outbox_row() {
    let env = Env::new();
    let mut app = app_role(&env);
    let result = app.transaction(|tx| -> Result<(), AuditError> {
        AuditStager::new().stage(tx, &operator_entry(None), None)?;
        Err(AuditError::Pg(melt_pg::PgError::Protocol(
            "injected fault".into(),
        )))
    });
    assert!(result.is_err());
    assert_eq!(outbox_count(&env), "0");
    assert_eq!(env.audit.drain_outbox(&mut app).unwrap(), 0);
    assert!(env.audit_rows().is_empty());
}

#[test]
fn a_keyless_stager_refuses_a_justification_and_stages_nothing() {
    let env = Env::new();
    let mut app = app_role(&env);
    let result = app.transaction(|tx| -> Result<(), AuditError> {
        let refused = AuditStager::new().stage(
            tx,
            &operator_entry(Some("ticket 1182: left the company")),
            None,
        );
        assert!(
            matches!(refused, Err(AuditError::UnsealedJustification)),
            "refused by name: {refused:?}"
        );
        let message = refused.unwrap_err().to_string();
        assert!(message.contains("unsealed"), "{message}");
        // The caller's transaction is still usable, and commits with nothing staged.
        Ok(())
    });
    result.unwrap();
    assert_eq!(outbox_count(&env), "0");
}

/// Every column of the read entries that does not differ from one write to the next, with the resource id.
fn read_entries(env: &Env) -> Vec<Vec<Option<String>>> {
    Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_audit"),
    ))
    .unwrap()
    .query(
        "select resource_id, action, actor_id, actor_kind, on_behalf_of, resource_type, result, detail::text, outbox_key::text, justification, xmin::text
         from audit_log where action = 'read' order by id",
        &[],
    )
    .unwrap()
    .rows
}

/// A registry with a KMS, a sensitive type `person` and a plain type `note`.
fn two_types(env: &Env) -> Registry {
    let reg = env
        .registry(env.audit.clone())
        .with_kms(Arc::new(Kms::new(vec![(1, [5u8; 32])]).unwrap()));
    let system = Accessor::system("schema-test");
    reg.register_type(
        &system,
        "person",
        &json!({"type":"object"}),
        &["ssn"],
        Some("key-person"),
    )
    .unwrap();
    reg.register_type(&system, "note", &json!({"type":"object"}), &[], None)
        .unwrap();
    reg
}

const GHOST: &str = "00000000-0000-0000-0000-000000000001";

#[test]
fn many_reads_match_single_reads_in_results_and_in_audit_rows() {
    let env = Env::new();
    let reg = two_types(&env);
    let tenant = uuid::Uuid::new_v4().to_string();
    let person = reg
        .create(
            &analyst(),
            "person",
            &json!({"ssn":"123", "name":"a"}),
            Some(&tenant),
        )
        .unwrap();
    let note = reg
        .create(&analyst(), "note", &json!({"t":"plain"}), None)
        .unwrap();
    let who = Accessor::worker("ingest", "person-1", Some("scheduled ingest"));
    let ids = [note.as_str(), GHOST, person.as_str(), note.as_str()];

    let single: Vec<_> = ids.iter().map(|id| reg.get(&who, id).unwrap()).collect();
    let many: Vec<_> = reg
        .get_many(&who, &ids)
        .unwrap()
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert_eq!(many, single);
    assert!(many[1].is_none());
    assert_eq!(many[0], many[3]);
    assert_eq!(many[2].as_ref().unwrap().properties["ssn"], "123");

    let rows = read_entries(&env);
    assert_eq!(rows.len(), 8, "one row for each position of each form");
    let (by_get, by_many) = rows.split_at(4);
    for (a, b) in by_get.iter().zip(by_many) {
        // Every field but the sealed justification and the transaction id is what `get` writes.
        assert_eq!(a[..9], b[..9]);
    }
    let kinds: Vec<_> = by_many
        .iter()
        .map(|r| (r[5].as_deref().unwrap(), r[6].as_deref().unwrap()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("note", "allowed"),
            ("unknown", "denied"),
            ("person", "allowed"),
            ("note", "allowed")
        ]
    );

    let mut xmins: Vec<_> = by_many.iter().map(|r| r[10].clone()).collect();
    xmins.sort();
    xmins.dedup();
    assert_eq!(xmins.len(), 4, "no two entries share a transaction");

    // Each justification opens under its own row's resource, and under no other resource of the call.
    for row in by_many {
        let sealed = row[9].as_deref().unwrap();
        for other in by_many {
            let opened = env.audit.open_justification(
                sealed,
                "read",
                "ingest",
                other[5].as_deref().unwrap(),
                other[0].as_deref().unwrap(),
            );
            let same = (&row[5], &row[0]) == (&other[5], &other[0]);
            assert_eq!(opened.ok().as_deref(), same.then_some("scheduled ingest"));
        }
    }
}

#[test]
fn a_full_list_of_unknown_ids_is_traced_one_row_each() {
    let env = Env::new();
    let reg = env.registry(env.audit.clone());
    let ids: Vec<String> = (0..melt_data::registry::MAX_READ_MANY)
        .map(|n| format!("00000000-0000-0000-0000-{n:012}"))
        .collect();
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let result = reg.get_many(&analyst(), &ids).unwrap();
    assert!(result.iter().all(|r| matches!(r, Ok(None))));
    let rows = read_entries(&env);
    let traced: Vec<_> = rows.iter().map(|r| r[0].as_deref().unwrap()).collect();
    assert_eq!(traced, ids);
    assert!(rows.iter().all(|r| r[6].as_deref() == Some("denied")));
}

#[test]
fn a_many_read_is_audited_before_any_property_is_fetched() {
    let env = Env::new();
    let good = two_types(&env);
    let id = good
        .create(&analyst(), "note", &json!({"t":"secret"}), None)
        .unwrap();
    env.app_admin()
        .batch_execute(&format!(
            "REVOKE SELECT ON entities FROM {role};
             GRANT SELECT (id, type, tenant_id) ON entities TO {role}",
            role = env.pg.name("app_rw")
        ))
        .unwrap();

    let blind = env.registry(broken_audit(&env));
    match blind.get_many(&analyst(), &[&id]) {
        Err(DataError::AuditUnavailable(_)) => {}
        other => panic!("the audit must come first, got {other:?}"),
    }
    assert!(read_entries(&env).is_empty());
    assert!(matches!(
        good.get_many(&analyst(), &[&id]),
        Err(DataError::Pg(_))
    ));
    assert_eq!(read_entries(&env).len(), 1);
}

#[test]
fn a_damaged_entity_fails_at_its_own_position_only() {
    let env = Env::new();
    let reg = two_types(&env);
    let make = || {
        reg.create(&analyst(), "person", &json!({"ssn":"x"}), None)
            .unwrap()
    };
    let (good, envelope, clear) = (make(), make(), make());
    let note = reg
        .create(&analyst(), "note", &json!({"t":"x"}), None)
        .unwrap();
    let mut admin = env.app_admin();
    admin.query("update entities set properties = jsonb_set(properties, '{ssn,$enc}', '\"damaged\"') where id = $1::uuid", &[Some(&envelope)]).unwrap();
    admin.query("update entities set properties = jsonb_set(properties, '{ssn}', '\"plain\"') where id = $1::uuid", &[Some(&clear)]).unwrap();

    let result = reg
        .get_many(&analyst(), &[&envelope, &good, &clear, &note])
        .unwrap();
    assert!(matches!(result[0], Err(DataError::Kms(_))), "{result:?}");
    assert!(matches!(result[1], Ok(Some(_))), "{result:?}");
    assert!(
        matches!(result[2], Err(DataError::Corrupt(_))),
        "{result:?}"
    );
    assert!(matches!(result[3], Ok(Some(_))), "{result:?}");
    let rows = read_entries(&env);
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().all(|r| r[6].as_deref() == Some("allowed")));

    let no_kms = env.registry(env.audit.clone());
    let result = no_kms.get_many(&analyst(), &[&good, &note]).unwrap();
    assert!(
        matches!(result[0], Err(DataError::EncryptionRequired(_))),
        "{result:?}"
    );
    assert!(matches!(result[1], Ok(Some(_))), "{result:?}");
}
