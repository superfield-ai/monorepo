//! Registry and validated writes against real Postgres, as the app role.

use melt_core::Redacted;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_data::registry::{Accessor, DataError, Registry};
use melt_data::schema::apply_app;
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use serde_json::{from_str as parse, json, Value};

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

fn registry(pg: &Scope) -> Registry {
    let roles = default_roles_for(&pg.suffix)
        .into_iter()
        .map(|r| (r, Redacted::new("pw".to_string())))
        .collect();
    run(&InitPlan {
        admin: opts(pg, USER, &pg.password, DATABASE),
        roles,
    })
    .unwrap();
    apply_app(
        &mut Connection::connect(&opts(pg, USER, &pg.password, &pg.name("superfield_app")))
            .unwrap(),
    )
    .unwrap();
    apply_audit(
        &mut Connection::connect(&opts(pg, USER, &pg.password, &pg.name("superfield_audit")))
            .unwrap(),
    )
    .unwrap();
    let kms = std::sync::Arc::new(melt_cred::kms::Kms::new(vec![(1, [3u8; 32])]).unwrap());
    let audit = std::sync::Arc::new(AuditLog::new(
        Pool::new(
            opts(pg, &pg.name("audit_w"), "pw", &pg.name("superfield_audit")),
            2,
        ),
        kms,
    ));
    Registry::new(
        Pool::new(
            opts(pg, &pg.name("app_rw"), "pw", &pg.name("superfield_app")),
            3,
        ),
        audit,
    )
}

fn who() -> Accessor {
    Accessor::user("tester", Some("test"))
}

const CUSTOMER: &str = r#"{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1},"tier":{"enum":["free","paid"]}},"additionalProperties":false}"#;

#[test]
fn validated_create_get_update() {
    let pg = shared().scope();
    let reg = registry(&pg);
    reg.register_type(
        &Accessor::system("schema-test"),
        "customer",
        &parse::<Value>(CUSTOMER).unwrap(),
        &[],
        None,
    )
    .unwrap();
    reg.register_type(
        &Accessor::system("schema-test"),
        "customer",
        &parse::<Value>(CUSTOMER).unwrap(),
        &[],
        None,
    )
    .expect("re-register replaces");

    let id = reg
        .create(
            &who(),
            "customer",
            &parse::<Value>(r#"{"name":"Ada","tier":"paid"}"#).unwrap(),
            None,
        )
        .unwrap();
    let got = reg.get(&who(), &id).unwrap().unwrap();
    assert_eq!((got.entity_type.as_str(), got.version), ("customer", 1));
    assert_eq!(got.properties.get("name").unwrap().as_str(), Some("Ada"));

    // Invalid entities never reach the table.
    for doc in [
        r#"{}"#,
        r#"{"name":""}"#,
        r#"{"name":"x","tier":"gold"}"#,
        r#"{"name":"x","extra":1}"#,
        r#"[]"#,
    ] {
        assert!(
            matches!(
                reg.create(&who(), "customer", &parse(doc).unwrap(), None),
                Err(DataError::Invalid(_))
            ),
            "{doc}"
        );
    }
    assert!(matches!(
        reg.create(&who(), "ghost", &parse::<Value>("{}").unwrap(), None),
        Err(DataError::UnknownType(_))
    ));
    let mut admin =
        Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app"))).unwrap();
    assert_eq!(
        admin
            .query("select count(*)::int from entities", &[])
            .unwrap()
            .rows[0][0]
            .as_deref(),
        Some("1")
    );

    // Optimistic locking.
    assert!(reg
        .update(
            &who(),
            &id,
            &parse::<Value>(r#"{"name":"Ada L"}"#).unwrap(),
            1
        )
        .unwrap());
    assert!(
        !reg.update(
            &who(),
            &id,
            &parse::<Value>(r#"{"name":"stale"}"#).unwrap(),
            1
        )
        .unwrap(),
        "version moved on"
    );
    let got = reg.get(&who(), &id).unwrap().unwrap();
    assert_eq!(
        (got.version, got.properties.get("name").unwrap().as_str()),
        (2, Some("Ada L"))
    );
    assert!(
        matches!(
            reg.update(&who(), &id, &parse::<Value>(r#"{"name":""}"#).unwrap(), 2),
            Err(DataError::Invalid(_))
        ),
        "updates are validated too"
    );

    assert!(reg
        .get(&who(), "00000000-0000-0000-0000-000000000000")
        .unwrap()
        .is_none());
}

#[test]
fn schemas_melt_cannot_enforce_are_never_stored() {
    let pg = shared().scope();
    let reg = registry(&pg);
    let e = reg
        .register_type(
            &Accessor::system("schema-test"),
            "x",
            &parse::<Value>(r#"{"pattern":"^a"}"#).unwrap(),
            &[],
            None,
        )
        .unwrap_err();
    assert!(matches!(e, DataError::BadSchema(_)));
    assert!(matches!(
        reg.create(&who(), "x", &parse::<Value>("{}").unwrap(), None),
        Err(DataError::UnknownType(_))
    ));
}

#[test]
fn sensitive_types_are_refused_until_encryption_exists() {
    let pg = shared().scope();
    let reg = registry(&pg);
    reg.register_type(
        &Accessor::system("schema-test"),
        "person",
        &parse::<Value>(r#"{"type":"object"}"#).unwrap(),
        &["ssn"],
        Some("key-person"),
    )
    .unwrap();
    let e = reg
        .create(
            &who(),
            "person",
            &parse::<Value>(r#"{"ssn":"123-45-6789"}"#).unwrap(),
            None,
        )
        .unwrap_err();
    assert!(matches!(e, DataError::EncryptionRequired(_)));
    // A sensitive list without a key is refused by the database.
    let e = reg
        .register_type(
            &Accessor::system("schema-test"),
            "bad",
            &parse::<Value>(r#"{"type":"object"}"#).unwrap(),
            &["ssn"],
            None,
        )
        .unwrap_err();
    assert_eq!(
        match e {
            DataError::Pg(p) => p.sqlstate().map(str::to_string),
            _ => None,
        }
        .as_deref(),
        Some("23514")
    );
    let mut admin =
        Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app"))).unwrap();
    assert_eq!(
        admin
            .query("select count(*)::int from entities", &[])
            .unwrap()
            .rows[0][0]
            .as_deref(),
        Some("0"),
        "nothing was stored"
    );
}

#[test]
fn hostile_strings_are_data() {
    let pg = shared().scope();
    let reg = registry(&pg);
    reg.register_type(
        &Accessor::system("schema-test"),
        "note",
        &parse::<Value>(r#"{"type":"object"}"#).unwrap(),
        &[],
        None,
    )
    .unwrap();
    let evil = "x'); drop table entities; --";
    let doc = json!({ "t": evil });
    let id = reg.create(&who(), "note", &doc, None).unwrap();
    assert_eq!(
        reg.get(&who(), &id)
            .unwrap()
            .unwrap()
            .properties
            .get("t")
            .unwrap()
            .as_str(),
        Some(evil)
    );
    assert!(reg
        .register_type(
            &Accessor::system("schema-test"),
            "t'); drop table entity_types; --",
            &parse::<Value>(r#"{"type":"object"}"#).unwrap(),
            &[],
            None
        )
        .is_ok());
    assert!(reg.get(&who(), &id).unwrap().is_some(), "tables are intact");
}
