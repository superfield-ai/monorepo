//! The new-user journey on one local Platform (`platform/docs/onboarding.md` section 3, PRD P18): real Postgres,
//! the real Platform binary, the real `git` client, and a fake OpenAI-compatible model provider on loopback.
//! The journey is in `common/acceptance/journey.rs`: a claim, the billing decision, a metered Dave reply, and an
//! audited first push. The same journey runs against a deployed edge in the Stage 3 acceptance suite.
//!
//! No test calls a real provider or needs a real key. Test prices only. A missing prerequisite fails the test.

mod common;

use std::os::unix::fs::PermissionsExt as _;
use std::process::{Child, Command, Stdio};

use common::acceptance::fake_provider::FakeProvider;
use common::acceptance::journey::{new_user_journey, DAVE_MODEL, DAVE_PROVIDER, PRICES_JSON};
use common::acceptance::onboarding::Dir;
use common::acceptance::{Db, Log, Target};
use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, DATABASE, USER};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const DB: &str = "acceptance_journey";

fn opts(pg: &TestPg, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: Redacted::new(pg.password.clone()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

struct Api {
    child: Child,
    origin: String,
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn new_user_journey_runs_on_one_platform() {
    let fake = FakeProvider::start();
    let pg = melt_runtime::testpg::start();
    let dir = Dir::new("journey");
    // The provider key Platform reads from a 0600 file, as a deployed Platform reads its mounted secret.
    let key_file = dir.join("provider.key");
    std::fs::write(
        &key_file,
        format!("fake-provider-key-{}", uuid::Uuid::new_v4().simple()),
    )
    .unwrap();
    std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let platform = || {
        let mut cmd = Command::new(
            &*std::env::var("CARGO_BIN_EXE_superfield-platform")
                .unwrap()
                .leak(),
        );
        cmd.env("PLATFORM_TOKEN", TOKEN)
            .env("PLATFORM_DATA_DIR", dir.join("data"))
            .env_remove("PLATFORM_PUBLIC_ORIGIN")
            .env("MELT_DB_HOST", pg.host)
            .env("MELT_DB_PORT", pg.port.to_string())
            .env("MELT_DB_USER", USER)
            .env("MELT_DB_CREDENTIALS", "ccsd-env-lower-security")
            .env("MELT_DB_PASSWORD", &pg.password)
            .env("MELT_DB_NAME", DB)
            .env(
                "PLATFORM_DB_TIMEOUT_SECS",
                melt_runtime::testpg::CLIENT_TIMEOUT.as_secs().to_string(),
            )
            .env("PLATFORM_DAVE_PROVIDER", DAVE_PROVIDER)
            .env("PLATFORM_DAVE_BASE_URL", &fake.base_url)
            .env("PLATFORM_DAVE_MODEL", DAVE_MODEL)
            .env("PLATFORM_DAVE_API_KEY_FILE", &key_file)
            .stderr(Stdio::null());
        cmd
    };
    Connection::connect(&opts(&pg, DATABASE))
        .unwrap()
        .batch_execute(&format!("create database {DB}"))
        .unwrap();
    let out = platform().arg("seed").output().unwrap();
    assert!(
        out.status.success(),
        "seed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // One reply costs 1.00 USD.
    let prices = dir.join("prices.json");
    std::fs::write(&prices, PRICES_JSON).unwrap();
    let loaded = platform()
        .arg("prices")
        .arg("load")
        .arg(&prices)
        .output()
        .unwrap();
    assert!(
        loaded.status.success(),
        "prices load: {}",
        String::from_utf8_lossy(&loaded.stderr)
    );
    let (child, port) = common::spawn_ready(&mut platform());
    let api = Api {
        child,
        origin: format!("http://127.0.0.1:{port}"),
    };

    let target = Target {
        origin: api.origin.clone(),
        ca: None,
        token: TOKEN.into(),
        db: Some(Db {
            host: pg.host.into(),
            port: pg.port,
            user: USER.into(),
            password: pg.password.clone(),
            database: DB.into(),
        }),
        log: Log::None,
    };
    new_user_journey(&target, &fake);
}
