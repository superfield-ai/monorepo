//! The shared setup of the chunked content tests: real Postgres, a registry with a KMS, and one content type.

// Each test file that includes this uses a part of it.
#![allow(dead_code)]

use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_data::registry::content::NewContent;
use melt_data::registry::{Accessor, DataError, Registry};
use melt_data::schema::apply_app;
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use serde_json::json;
use std::io::Read;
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

pub struct Env {
    pg: Scope,
    pub kms: Arc<Kms>,
    pub reg: Registry,
}

impl Env {
    pub fn new() -> Env {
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
        let kms = Arc::new(Kms::new(vec![(1, [5u8; 32])]).unwrap());
        let reg = registry(&pg, kms.clone());
        reg.register_type(
            &Accessor::system("test"),
            "document",
            &json!({"type": "object", "properties": {"title": {"type": "string"}, "body": {"type": "string"}, "scan": {"type": "string"}, "pages": {"type": "integer"}}}),
            &["body", "scan", "pages"],
            Some("document-key"),
        )
        .unwrap();
        Env { pg, kms, reg }
    }

    /// Another registry on the same databases, with other keys.
    pub fn registry_with(&self, kms: Arc<Kms>) -> Registry {
        registry(&self.pg, kms)
    }

    pub fn app_admin(&self) -> Connection {
        let db = self.pg.name("superfield_app");
        Connection::connect(&opts(&self.pg, USER, &self.pg.password, &db)).unwrap()
    }

    pub fn audit_admin(&self) -> Connection {
        let db = self.pg.name("superfield_audit");
        Connection::connect(&opts(&self.pg, USER, &self.pg.password, &db)).unwrap()
    }

    /// Run one statement on the app database as the admin, as someone writing around the registry would.
    pub fn tamper(&self, sql: &str, params: &[Option<&str>]) {
        let r = self.app_admin().query(sql, params).unwrap();
        assert!(
            r.affected().is_none_or(|n| n > 0),
            "tamper changed nothing: {sql}"
        );
    }

    pub fn count(&self, sql: &str) -> i64 {
        self.app_admin().query(sql, &[]).unwrap().rows[0][0]
            .as_deref()
            .unwrap()
            .parse()
            .unwrap()
    }

    /// Make every audit write fail, as an unreachable audit store would.
    pub fn break_audit(&self) {
        let role = self.pg.name("audit_w");
        self.audit_admin()
            .batch_execute(&format!("revoke insert on audit_log from \"{role}\""))
            .unwrap();
    }

    /// `(action, resource_type, result)` of every audit entry about `id`, oldest first.
    pub fn audit_of(&self, id: &str) -> Vec<(String, String, String)> {
        self.audit_admin()
            .query(
                "select action, resource_type, result from audit_log where resource_id = $1 order by id",
                &[Some(id)],
            )
            .unwrap()
            .rows
            .into_iter()
            .map(|r| {
                (
                    r[0].clone().unwrap(),
                    r[1].clone().unwrap(),
                    r[2].clone().unwrap(),
                )
            })
            .collect()
    }

    /// Store `source` as the `body` content of a new document.
    pub fn store(&self, size: u64, source: &mut dyn Read) -> Result<String, DataError> {
        self.reg.create_with_content(
            &who(),
            "document",
            &json!({"title": "report"}),
            None,
            NewContent {
                name: "body",
                size,
                source,
            },
        )
    }
}

fn registry(pg: &Scope, kms: Arc<Kms>) -> Registry {
    let audit = Arc::new(AuditLog::new(
        Pool::new(
            opts(pg, &pg.name("audit_w"), "pw", &pg.name("superfield_audit")),
            2,
        ),
        kms.clone(),
    ));
    let pool = Pool::new(
        opts(pg, &pg.name("app_rw"), "pw", &pg.name("superfield_app")),
        3,
    );
    Registry::new(pool, audit).with_kms(kms)
}

pub fn who() -> Accessor {
    Accessor::user("reader-1", Some("original document download"))
}

/// The byte at `at` of the test content: every position differs from its neighbours and from the same offset in
/// another chunk, so a misplaced chunk or byte shows.
pub fn byte_at(at: u64) -> u8 {
    (at.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as u8
}

/// `size` bytes of the test content, made as they are read, so the source holds none of it.
pub struct Pattern {
    pub at: u64,
    pub size: u64,
}

impl Read for Pattern {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        // Short reads, as a socket gives, so the writer must fill each chunk itself.
        let n = (self.size - self.at).min(buf.len().min(64 * 1024 - 1) as u64) as usize;
        for b in &mut buf[..n] {
            *b = byte_at(self.at);
            self.at += 1;
        }
        Ok(n)
    }
}
