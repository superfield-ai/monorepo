//! Tenant isolation on the Git remote, end to end (`docs/architecture.md`, "Tenants and Git ingress"): real
//! Postgres, the real Platform binary, a real `ccsd`, the real `sf` binary, and the real `git` client against
//! throwaway repositories in a temporary directory. Two agents claim from two browsers, so they sit in two
//! tenants. Each creates, pushes, and fetches its own repository. Every cross-tenant create, push, and fetch
//! answers the same 404 as a repository that does not exist. A recovery keeps the agent's tenant.
//!
//! The denial scenario lives in `common::acceptance::tenants`, where `stage3_acceptance.rs` runs it against the
//! `melt deploy` edge too. This file starts the local Platform and runs that scenario, and keeps the recovery and
//! legacy-agent tests local.

mod common;

use common::acceptance::tenants::{
    assert_hidden, browser_pairing, create, cross_tenant_denial, enroll, fetch, me, push_new,
    sf_ok, token_of,
};
use common::acceptance::{Db, Log, Target};
use common::ccsd::Ccsd;

use melt_runtime::testpg::{TestPg, DATABASE, USER};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let d = std::env::temp_dir().join(format!(
            "platform-tenants-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The database of `pg` named `database`, as a scenario reads it.
fn db_of(pg: &TestPg, database: &str) -> Db {
    Db {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: pg.password.clone(),
        database: database.into(),
    }
}

/// A local Platform process. Dropping it kills the process and removes its data directory.
struct Platform {
    child: Child,
    target: Target,
    _dir: Dir,
}

impl Drop for Platform {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_platform(pg: &TestPg, db: &str) -> Platform {
    let dir = Dir::new("api");
    let platform = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_superfield-platform"));
        cmd.env("PLATFORM_TOKEN", TOKEN)
            .env("PLATFORM_DATA_DIR", &dir.0)
            .env_remove("PLATFORM_PUBLIC_ORIGIN")
            .env("PLATFORM_DB_HOST", pg.host)
            .env("PLATFORM_DB_PORT", pg.port.to_string())
            .env("PLATFORM_DB_USER", USER)
            .env("PLATFORM_DB_PASSWORD", &pg.password)
            .env("PLATFORM_DB_NAME", db)
            .env(
                "PLATFORM_DB_TIMEOUT_SECS",
                melt_runtime::testpg::CLIENT_TIMEOUT.as_secs().to_string(),
            )
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd
    };
    db_of(pg, DATABASE)
        .connect()
        .batch_execute(&format!("create database {db}"))
        .unwrap();
    let out = platform().arg("seed").output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (child, port) = common::spawn_ready(&mut platform());
    Platform {
        child,
        target: Target {
            origin: format!("http://127.0.0.1:{port}"),
            ca: None,
            token: TOKEN.into(),
            db: Some(db_of(pg, db)),
            log: Log::None,
        },
        _dir: dir,
    }
}

#[test]
fn two_tenants_reach_only_their_own_repositories() {
    let pg = melt_runtime::testpg::start();
    let platform = start_platform(&pg, "tenants_two");
    let home = Dir::new("home");
    cross_tenant_denial(
        &platform.target,
        Path::new(env!("CARGO_BIN_EXE_sf")),
        &home.0,
    );
}

#[test]
fn recovery_keeps_the_tenant_and_its_repositories() {
    let pg = melt_runtime::testpg::start();
    let platform = start_platform(&pg, "tenants_recover");
    let t = &platform.target;
    let sf = Path::new(env!("CARGO_BIN_EXE_sf"));
    let ccsd = Ccsd::start();
    let home = Dir::new("home");
    let a = enroll(t, sf, &ccsd, &home.0, "a");
    let b = enroll(t, sf, &ccsd, &home.0, "b");
    assert_eq!(create(t, &a.token, None, "kept").status, 201);
    assert_eq!(create(t, &b.token, None, "theirs").status, 201);
    let url = t.git_url(&a.tenant, "kept");
    push_new(t, &a.token, &url, &home.0.join("push"), "before");

    // The browser is lost. The agent recovers onto a new one.
    sf_ok(
        t,
        sf,
        &ccsd.socket,
        &a.state,
        &["recover", &browser_pairing(t)],
    );
    let after = me(t, &a.token);
    assert_eq!(after["agent_id"], a.agent_id.as_str());
    assert_eq!(
        after["tenant_id"],
        a.tenant.as_str(),
        "recovery keeps the tenant"
    );

    // The session from before and a renewed one both reach the tenant's repository.
    assert_eq!(
        fetch(t, &a.token, &url, &home.0.join("old-session")),
        "before"
    );
    sf_ok(t, sf, &ccsd.socket, &a.state, &["login"]);
    let renewed = token_of(&a.state);
    assert_ne!(renewed, a.token);
    assert_eq!(me(t, &renewed)["tenant_id"], a.tenant.as_str());
    let dir = home.0.join("renewed");
    assert_eq!(fetch(t, &renewed, &url, &dir), "before");
    std::fs::write(dir.join("README.md"), "after").unwrap();
    t.git_ok(None, &dir, &["commit", "-qam", "after"]);
    t.git_ok(Some(&renewed), &dir, &["push", "-q", "origin", "HEAD:main"]);
    assert_eq!(fetch(t, &renewed, &url, &home.0.join("again")), "after");
    assert_eq!(create(t, &renewed, None, "second").status, 201);

    // It still reaches nothing of the other tenant's.
    assert_hidden(t, &renewed, &b.tenant, "theirs");
}

#[test]
fn an_agent_without_a_tenant_reaches_nothing_until_its_next_session_gives_it_one() {
    let pg = melt_runtime::testpg::start();
    let platform = start_platform(&pg, "tenants_legacy");
    let t = &platform.target;
    let sf = Path::new(env!("CARGO_BIN_EXE_sf"));
    let ccsd = Ccsd::start();
    let home = Dir::new("home");
    let a = enroll(t, sf, &ccsd, &home.0, "a");
    assert_eq!(create(t, &a.token, None, "app").status, 201);

    // An agent enrolled before tenants existed has none.
    t.db()
        .connect()
        .batch_execute(&format!(
            "update agents set tenant_id = null where agent_id = '{}'",
            a.agent_id
        ))
        .unwrap();
    assert!(me(t, &a.token)["tenant_id"].is_null());
    // The lookup happens on every request, so the change holds at once for the session it already has.
    assert_eq!(create(t, &a.token, None, "more").status, 404);
    assert_hidden(t, &a.token, &a.tenant, "app");

    // Its next session gives it a new tenant of its own, and a later one keeps it.
    sf_ok(t, sf, &ccsd.socket, &a.state, &["login"]);
    let token = token_of(&a.state);
    let fresh = me(t, &token)["tenant_id"]
        .as_str()
        .expect("a tenant after renewal")
        .to_string();
    assert_ne!(fresh, a.tenant);
    assert_eq!(create(t, &token, None, "more").status, 201);
    sf_ok(t, sf, &ccsd.socket, &a.state, &["login"]);
    assert_eq!(me(t, &token_of(&a.state))["tenant_id"], fresh.as_str());
}
