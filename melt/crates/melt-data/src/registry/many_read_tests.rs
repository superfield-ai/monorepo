//! `get_many` seen from inside: which statements reach the app database, what the audit database holds when the
//! properties are fetched, and what a change between the lookup and the fetch does. `Exec` is crate private, so these
//! run here, on real Postgres.

use super::*;
use crate::audit::apply_audit;
use crate::init::{default_roles_for, run, InitPlan};
use crate::schema::apply_app;
use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection, Rows};
use melt_runtime::testpg::{shared, Scope, CLIENT_TIMEOUT, DATABASE, USER};

type Hook<'h> = Box<dyn FnMut() + 'h>;

/// Records each statement. The hook runs just before the statement that reads `entities.properties`.
struct Recorder<'h, X: Exec> {
    inner: X,
    sql: Vec<String>,
    before_fetch: Option<Hook<'h>>,
}

impl<X: Exec> Exec for Recorder<'_, X> {
    fn run(&mut self, sql: &str, params: &[Option<&str>]) -> Result<Rows, PgError> {
        if sql.contains("properties") {
            if let Some(hook) = &mut self.before_fetch {
                hook();
            }
        }
        self.sql.push(sql.to_string());
        self.inner.run(sql, params)
    }
}

struct Env {
    pg: Scope,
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
        let admin =
            |db: &str| Connection::connect(&opts(&pg, USER, &pg.password, &pg.name(db))).unwrap();
        apply_app(&mut admin("superfield_app")).unwrap();
        apply_audit(&mut admin("superfield_audit")).unwrap();
        let audit = Arc::new(AuditLog::new(
            Pool::new(
                opts(&pg, &pg.name("audit_w"), "pw", &pg.name("superfield_audit")),
                2,
            ),
            Arc::new(Kms::new(vec![(1, [8u8; 32])]).unwrap()),
        ));
        let reg = Registry::new(
            Pool::new(
                opts(&pg, &pg.name("app_rw"), "pw", &pg.name("superfield_app")),
                3,
            ),
            audit,
        );
        for name in ["note", "memo", "card"] {
            reg.register_type(
                &Accessor::system("test"),
                name,
                &json!({"type": "object"}),
                &[],
                None,
            )
            .unwrap();
        }
        Env { pg, reg }
    }

    fn admin(&self, db: &str) -> Connection {
        Connection::connect(&opts(&self.pg, USER, &self.pg.password, &self.pg.name(db))).unwrap()
    }

    fn create(&self, entity_type: &str) -> String {
        self.reg
            .create(&who(), entity_type, &json!({"t": "x"}), None)
            .unwrap()
    }

    /// `(resource_id, result)` of every read entry, in the order written.
    fn reads(&self) -> Vec<(String, String)> {
        self.admin("superfield_audit")
            .query(
                "select resource_id, result from audit_log where action = 'read' order by id",
                &[],
            )
            .unwrap()
            .rows
            .into_iter()
            .map(|r| (r[0].clone().unwrap(), r[1].clone().unwrap()))
            .collect()
    }

    fn recorder(&self) -> Recorder<'static, Connection> {
        Recorder {
            inner: Connection::connect(&opts(
                &self.pg,
                &self.pg.name("app_rw"),
                "pw",
                &self.pg.name("superfield_app"),
            ))
            .unwrap(),
            sql: Vec::new(),
            before_fetch: None,
        }
    }

    /// The statements one call of the shared body issues.
    fn statements(&self, ids: &[&str]) -> (Result<ManyRead, DataError>, usize) {
        let mut rec = self.recorder();
        let result = self.reg.get_many_on(&mut rec, &who(), ids);
        (result, rec.sql.len())
    }
}

fn opts(pg: &Scope, user: &str, pw: &str, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: user.into(),
        password: Redacted::new(pw.into()),
        database: db.into(),
        timeout: Some(CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

fn who() -> Accessor {
    Accessor::user("analyst-7", Some("quarterly review"))
}

fn ghost(n: usize) -> String {
    format!("00000000-0000-0000-0000-{n:012}")
}

fn refs(ids: &[String]) -> Vec<&str> {
    ids.iter().map(String::as_str).collect()
}

fn found(result: &ManyRead) -> usize {
    result.iter().filter(|r| matches!(r, Ok(Some(_)))).count()
}

#[test]
fn the_statement_count_does_not_grow_with_the_ids_or_the_types() {
    let env = Env::new();
    let two = [env.create("note"), env.create("note")];
    let (result, statements) = env.statements(&refs(&two));
    assert_eq!((found(&result.unwrap()), statements), (2, 3));

    let many: Vec<String> = (0..200)
        .map(|i| env.create(["note", "memo", "card"][i % 3]))
        .collect();
    let (result, statements) = env.statements(&refs(&many));
    assert_eq!((found(&result.unwrap()), statements), (200, 3));

    let unknown = [ghost(1), ghost(2)];
    let (result, statements) = env.statements(&refs(&unknown));
    assert_eq!((found(&result.unwrap()), statements), (0, 1));
}

#[test]
fn refused_input_and_an_empty_list_reach_neither_database() {
    let env = Env::new();
    let (result, statements) = env.statements(&[]);
    assert!(result.unwrap().is_empty());
    assert_eq!(statements, 0);

    let good = ghost(1);
    let too_many = vec![good.as_str(); MAX_READ_MANY + 1];
    for ids in [vec![good.as_str(), "not-a-uuid"], too_many] {
        let (result, statements) = env.statements(&ids);
        assert!(matches!(result, Err(DataError::BadInput(_))), "{result:?}");
        assert_eq!(statements, 0);
        assert!(matches!(
            env.reg.get_many(&who(), &ids),
            Err(DataError::BadInput(_))
        ));
    }
    assert!(env.reg.get_many(&who(), &[]).unwrap().is_empty());
    assert!(env.reads().is_empty());

    let full = vec![good.as_str(); MAX_READ_MANY];
    assert_eq!(
        env.reg.get_many(&who(), &full).unwrap().len(),
        MAX_READ_MANY
    );
    assert_eq!(env.reads().len(), MAX_READ_MANY);
}

#[test]
fn every_entry_is_committed_before_the_first_property_is_fetched() {
    let env = Env::new();
    let ids = [env.create("note"), ghost(1), env.create("memo")];
    let mut seen = None;
    let mut admin = env.admin("superfield_audit");
    let mut rec = env.recorder();
    rec.before_fetch = Some(Box::new(|| {
        let rows = admin
            .query(
                "select count(*)::text from audit_log where action = 'read'",
                &[],
            )
            .unwrap()
            .rows;
        seen = rows[0][0].clone();
    }));
    env.reg.get_many_on(&mut rec, &who(), &refs(&ids)).unwrap();
    drop(rec);
    assert_eq!(seen.as_deref(), Some("3"));
}

#[test]
fn an_entity_deleted_between_the_lookup_and_the_fetch_reads_as_missing_with_its_allowed_entry() {
    let env = Env::new();
    let ids = [env.create("note"), env.create("note")];
    let mut admin = env.admin("superfield_app");
    let mut rec = env.recorder();
    rec.before_fetch = Some(Box::new(|| {
        admin
            .query("delete from entities where id = $1::uuid", &[Some(&ids[0])])
            .unwrap();
    }));
    let result = env.reg.get_many_on(&mut rec, &who(), &refs(&ids)).unwrap();
    drop(rec);
    assert!(matches!(result[0], Ok(None)), "{result:?}");
    assert!(matches!(result[1], Ok(Some(_))), "{result:?}");
    assert_eq!(
        env.reads(),
        ids.clone().map(|id| (id, "allowed".to_string())).to_vec()
    );
}

#[test]
fn an_id_that_appears_between_the_lookup_and_the_fetch_reads_as_missing_with_its_denied_entry() {
    let env = Env::new();
    let ids = [env.create("note"), ghost(7)];
    let mut admin = env.admin("superfield_app");
    let mut rec = env.recorder();
    rec.before_fetch = Some(Box::new(|| {
        admin
            .query(
                "insert into entities (id, type, properties) values ($1::uuid, 'note', '{\"t\":\"late\"}')",
                &[Some(&ids[1])],
            )
            .unwrap();
    }));
    let result = env.reg.get_many_on(&mut rec, &who(), &refs(&ids)).unwrap();
    assert!(matches!(result[0], Ok(Some(_))), "{result:?}");
    assert!(matches!(result[1], Ok(None)), "{result:?}");
    assert_eq!(env.reads()[1], (ids[1].clone(), "denied".to_string()));
}

#[test]
fn one_refused_entry_stops_the_fetch_and_keeps_every_other_entry() {
    let env = Env::new();
    let ids = [env.create("note"), env.create("memo"), env.create("card")];
    env.admin("superfield_audit")
        .batch_execute(&format!(
            "alter table audit_log add constraint refuse_one check (action <> 'read' or resource_id <> '{}')",
            ids[1]
        ))
        .unwrap();
    let mut rec = env.recorder();
    let result = env.reg.get_many_on(&mut rec, &who(), &refs(&ids));
    assert!(
        matches!(result, Err(DataError::AuditUnavailable(_))),
        "{result:?}"
    );
    assert!(
        rec.sql.iter().all(|s| !s.contains("properties")),
        "{:?}",
        rec.sql
    );
    let written: Vec<String> = env.reads().into_iter().map(|r| r.0).collect();
    assert_eq!(written, [ids[0].clone(), ids[2].clone()]);
}
