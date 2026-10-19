//! Field encryption through the registry, against real Postgres.

use melt_core::Redacted;
use melt_cred::kms::{Kms, KmsError};
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_data::registry::{Accessor, DataError, Registry};
use melt_data::schema::apply_app;
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use serde_json::{from_str, json, Value};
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
        Env {
            pg,
            kms: Arc::new(Kms::new(vec![(1, [5u8; 32])]).unwrap()),
        }
    }

    fn registry(&self, kms: Option<Arc<Kms>>) -> Registry {
        let audit_kms = Arc::new(Kms::new(vec![(1, [4u8; 32])]).unwrap());
        let audit = Arc::new(AuditLog::new(
            Pool::new(
                opts(
                    &self.pg,
                    &self.pg.name("audit_w"),
                    "pw",
                    &self.pg.name("superfield_audit"),
                ),
                2,
            ),
            audit_kms,
        ));
        let r = Registry::new(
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
        );
        match kms {
            Some(k) => r.with_kms(k),
            None => r,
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

    fn raw(&self, id: &str) -> Value {
        let text = self
            .admin()
            .query(
                "select properties::text from entities where id = $1::uuid",
                &[Some(id)],
            )
            .unwrap()
            .rows[0][0]
            .clone()
            .unwrap();
        from_str(&text).unwrap()
    }
}

fn who() -> Accessor {
    Accessor::user("tester", Some("test"))
}

fn person(reg: &Registry) {
    let schema = json!({"type":"object","required":["name"],"properties":{"name":{"type":"string"},"ssn":{"type":"string"},"age":{"type":"integer"}}});
    reg.register_type(
        &Accessor::system("schema-test"),
        "person",
        &schema,
        &["ssn", "age"],
        Some("key-person"),
    )
    .unwrap();
}

#[test]
fn registered_encryption_policy_cannot_be_downgraded_or_rekeyed_implicitly() {
    let env = Env::new();
    let reg = env.registry(Some(env.kms.clone()));
    person(&reg);
    let id = reg
        .create(&who(), "person", &json!({"name":"Ada","ssn":"123"}), None)
        .unwrap();
    let schema = json!({"type":"object","required":["name"],"properties":{"name":{"type":"string"},"ssn":{"type":"string"},"age":{"type":"integer"}}});
    for (sensitive, key) in [(&[][..], None), (&["ssn", "age"][..], Some("new-key"))] {
        assert!(matches!(
            reg.register_type(&who(), "person", &schema, sensitive, key),
            Err(DataError::BadInput(_))
        ));
    }
    assert!(matches!(
        reg.register_type(
            &who(),
            "person",
            &json!({"type":"object"}),
            &["ssn", "age"],
            Some("key-person")
        ),
        Err(DataError::BadInput(_))
    ));
    assert_eq!(
        reg.get(&who(), &id).unwrap().unwrap().properties["ssn"],
        "123"
    );
}

#[test]
fn sensitive_fields_are_ciphertext_at_rest_and_plaintext_through_the_registry() {
    let env = Env::new();
    let reg = env.registry(Some(env.kms.clone()));
    person(&reg);
    let id = reg
        .create(
            &who(),
            "person",
            &json!({"name":"Ada","ssn":"123-45-6789","age":36}),
            None,
        )
        .unwrap();

    // What the database holds.
    let raw = env.raw(&id);
    assert_eq!(raw["name"], "Ada", "non-sensitive fields stay readable");
    let dump = raw.to_string();
    assert!(
        !dump.contains("123-45-6789") && raw["age"] != 36 && raw["age"].is_object(),
        "no plaintext at rest: {dump}"
    );
    assert!(raw["ssn"]["$enc"].is_string() && raw["age"]["$enc"].is_string());

    // What the app sees.
    let got = reg.get(&who(), &id).unwrap().unwrap();
    assert_eq!(
        got.properties,
        json!({"name":"Ada","ssn":"123-45-6789","age":36})
    );

    // Backups hold ciphertext: a full-table text dump has no plaintext either (DATA-T-001).
    let all = env
        .admin()
        .query(
            "select string_agg(properties::text, ',') from entities",
            &[],
        )
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    assert!(!all.contains("123-45-6789"));

    // A missing sensitive property is fine.
    let id2 = reg
        .create(&who(), "person", &json!({"name":"Grace"}), None)
        .unwrap();
    assert_eq!(
        reg.get(&who(), &id2).unwrap().unwrap().properties,
        json!({"name":"Grace"})
    );
}

#[test]
fn every_write_uses_a_fresh_nonce() {
    let env = Env::new();
    let reg = env.registry(Some(env.kms.clone()));
    person(&reg);
    let a = reg
        .create(&who(), "person", &json!({"name":"x","ssn":"same"}), None)
        .unwrap();
    let b = reg
        .create(&who(), "person", &json!({"name":"x","ssn":"same"}), None)
        .unwrap();
    assert_ne!(
        env.raw(&a)["ssn"],
        env.raw(&b)["ssn"],
        "equal plaintext must not give equal ciphertext"
    );
}

#[test]
fn ciphertext_cannot_be_moved_between_entities_or_fields() {
    let env = Env::new();
    let reg = env.registry(Some(env.kms.clone()));
    person(&reg);
    let a = reg
        .create(
            &who(),
            "person",
            &json!({"name":"A","ssn":"aaa-aa-aaaa"}),
            None,
        )
        .unwrap();
    let b = reg
        .create(
            &who(),
            "person",
            &json!({"name":"B","ssn":"bbb-bb-bbbb"}),
            None,
        )
        .unwrap();
    // An attacker with write access to the table copies A's ssn envelope onto B.
    let stolen = env.raw(&a)["ssn"]["$enc"].as_str().unwrap().to_string();
    env.admin().query("update entities set properties = jsonb_set(properties, '{ssn}', jsonb_build_object('$enc', $2::text)) where id = $1::uuid", &[Some(&b), Some(&stolen)]).unwrap();
    assert!(matches!(
        reg.get(&who(), &b),
        Err(DataError::Kms(KmsError::DecryptFailed))
    ));
    // Moving it to another field of the same entity fails too.
    env.admin().query("update entities set properties = properties - 'ssn' || jsonb_build_object('age', jsonb_build_object('$enc', $2::text)) where id = $1::uuid", &[Some(&a), Some(&stolen)]).unwrap();
    assert!(matches!(
        reg.get(&who(), &a),
        Err(DataError::Kms(KmsError::DecryptFailed))
    ));
}

#[test]
fn plaintext_written_around_the_registry_is_detected_not_returned() {
    let env = Env::new();
    let reg = env.registry(Some(env.kms.clone()));
    person(&reg);
    let id = reg
        .create(&who(), "person", &json!({"name":"A","ssn":"x"}), None)
        .unwrap();
    env.admin().query("update entities set properties = jsonb_set(properties, '{ssn}', '\"sneaked-in\"') where id = $1::uuid", &[Some(&id)]).unwrap();
    assert!(matches!(
        reg.get(&who(), &id),
        Err(DataError::Corrupt("sensitive property is not encrypted"))
    ));
}

#[test]
fn without_a_kms_sensitive_types_are_refused_for_read_and_write() {
    let env = Env::new();
    let with = env.registry(Some(env.kms.clone()));
    person(&with);
    let id = with
        .create(&who(), "person", &json!({"name":"A","ssn":"x"}), None)
        .unwrap();
    let without = env.registry(None);
    assert!(matches!(
        without.create(&who(), "person", &json!({"name":"B"}), None),
        Err(DataError::EncryptionRequired(_))
    ));
    assert!(matches!(
        without.get(&who(), &id),
        Err(DataError::EncryptionRequired(_))
    ));
    assert!(matches!(
        without.update(&who(), &id, &json!({"name":"B"}), 1),
        Err(DataError::EncryptionRequired(_))
    ));
    // A sensitive type with no key id cannot be written even with a KMS.
    with.register_type(
        &Accessor::system("schema-test"),
        "keyless",
        &json!({"type":"object"}),
        &[],
        None,
    )
    .unwrap();
    let e = with
        .register_type(
            &Accessor::system("schema-test"),
            "bad",
            &json!({"type":"object"}),
            &["s"],
            None,
        )
        .unwrap_err();
    assert!(
        matches!(e, DataError::Pg(_)),
        "the database refuses sensitive columns without a key id"
    );
}

#[test]
fn update_reseals_and_validation_still_runs_on_plaintext() {
    let env = Env::new();
    let reg = env.registry(Some(env.kms.clone()));
    person(&reg);
    let id = reg
        .create(&who(), "person", &json!({"name":"A","ssn":"old"}), None)
        .unwrap();
    let before = env.raw(&id)["ssn"].clone();
    assert!(reg
        .update(&who(), &id, &json!({"name":"A","ssn":"new"}), 1)
        .unwrap());
    assert_ne!(env.raw(&id)["ssn"], before);
    assert_eq!(
        reg.get(&who(), &id).unwrap().unwrap().properties["ssn"],
        "new"
    );
    assert!(matches!(
        reg.update(&who(), &id, &json!({"name":"A","age":"not a number"}), 2),
        Err(DataError::Invalid(_))
    ));
    assert_eq!(
        reg.get(&who(), &id).unwrap().unwrap().properties["ssn"],
        "new",
        "failed update changed nothing"
    );
}

#[test]
fn update_uses_the_canonical_uuid_for_encryption_context() {
    let env = Env::new();
    let reg = env.registry(Some(env.kms.clone()));
    person(&reg);
    let id = reg
        .create(&who(), "person", &json!({"name":"A","ssn":"old"}), None)
        .unwrap();
    let alias = format!("{{{}}}", id.to_uppercase());
    assert!(reg
        .update(&who(), &alias, &json!({"name":"B","ssn":"new"}), 1)
        .unwrap());
    assert_eq!(
        reg.get(&who(), &id).unwrap().unwrap().properties["ssn"],
        "new"
    );
}

#[test]
fn rotation_reads_old_rows_and_reencrypt_stale_moves_them_to_the_new_key() {
    let env = Env::new();
    let reg = env.registry(Some(env.kms.clone()));
    person(&reg);
    let old_ids: Vec<String> = (0..5)
        .map(|i| {
            reg.create(
                &who(),
                "person",
                &json!({"name":format!("old{i}"),"ssn":format!("ssn-{i}")}),
                None,
            )
            .unwrap()
        })
        .collect();

    env.kms.rotate(2, [6u8; 32]).unwrap();
    let new_id = reg
        .create(&who(), "person", &json!({"name":"new","ssn":"fresh"}), None)
        .unwrap();
    let version_in_db =
        |id: &str| Kms::version_of(env.raw(id)["ssn"]["$enc"].as_str().unwrap()).unwrap();
    assert_eq!(version_in_db(&old_ids[0]), 1);
    assert_eq!(version_in_db(&new_id), 2);
    // Old rows stay readable the moment the new key exists.
    for (i, id) in old_ids.iter().enumerate() {
        assert_eq!(
            reg.get(&who(), id).unwrap().unwrap().properties["ssn"],
            format!("ssn-{i}")
        );
    }

    assert_eq!(
        reg.reencrypt_stale(&who(), "person").unwrap(),
        5,
        "only the five old rows"
    );
    for id in &old_ids {
        assert_eq!(version_in_db(id), 2);
    }
    assert_eq!(
        reg.reencrypt_stale(&who(), "person").unwrap(),
        0,
        "second run finds nothing"
    );
    for (i, id) in old_ids.iter().enumerate() {
        let e = reg.get(&who(), id).unwrap().unwrap();
        assert_eq!(e.properties["ssn"], format!("ssn-{i}"));
        assert_eq!(e.version, 2, "rewrite bumps the row version");
    }

    // With only the new key, everything still reads. Version 1 can be retired.
    let only_new = env.registry(Some(Arc::new(Kms::new(vec![(2, [6u8; 32])]).unwrap())));
    assert_eq!(
        only_new
            .get(&who(), &old_ids[3])
            .unwrap()
            .unwrap()
            .properties["ssn"],
        "ssn-3"
    );
}

#[test]
fn reencrypt_skips_types_without_sensitive_properties() {
    let env = Env::new();
    let reg = env.registry(Some(env.kms.clone()));
    reg.register_type(
        &Accessor::system("schema-test"),
        "note",
        &json!({"type":"object"}),
        &[],
        None,
    )
    .unwrap();
    reg.create(&who(), "note", &json!({"t":"x"}), None).unwrap();
    assert_eq!(reg.reencrypt_stale(&who(), "note").unwrap(), 0);
}
