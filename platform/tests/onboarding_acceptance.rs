//! The Stage 2 (M1) acceptance test: agent onboarding end to end, in the order a person and an agent
//! live it (`platform/docs/onboarding.md`, sections 1, 2, and 5).
//!
//! 1. An operator cuts a signed `sf` release from a throwaway copy of this repository, tagged
//!    `platform/v0.0.1`. The release tool builds `sf` itself from a clean clone of that tag, and the
//!    manifest records the commit and the toolchain. The monorepo itself is never tagged.
//! 2. Platform starts with a real Postgres database and serves that release.
//! 3. to 8. The scenario steps run against that Platform as [`m1_onboarding`] (in
//!    `common/acceptance/onboarding.rs`), the same steps the deployed acceptance run takes.
//!
//! The evidence is advisory: this test runs under the developer's own UID, with a release key the test
//! made, not under a protected runner.

mod common;

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use common::acceptance::onboarding::{build_release, m1_onboarding, Dir};
use common::acceptance::{Db, Log, Target};
use common::release::run;
use melt_runtime::testpg::USER;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const DB: &str = "onboarding";

fn platform(pg: &melt_runtime::testpg::TestPg) -> Command {
    let mut cmd = Command::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    );
    cmd.env("MELT_DB_HOST", pg.host)
        .env("MELT_DB_PORT", pg.port.to_string())
        .env("MELT_DB_USER", USER)
        .env("MELT_DB_CREDENTIALS", "ccsd-env-lower-security")
        .env("MELT_DB_PASSWORD", &pg.password)
        .env("MELT_DB_NAME", DB)
        .env(
            "PLATFORM_DB_TIMEOUT_SECS",
            melt_runtime::testpg::CLIENT_TIMEOUT.as_secs().to_string(),
        )
        .env_remove("PLATFORM_PUBLIC_ORIGIN")
        .stderr(Stdio::null());
    cmd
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
fn m1_onboarding_end_to_end() {
    // ---- 1. A signed release from a tagged throwaway repository ----
    let work = Dir::new("work");
    let release_dir: PathBuf = build_release(&work.0);

    // ---- 2. Platform on Postgres, serving the release ----
    let pg = melt_runtime::testpg::start();
    pg.psql(&format!("create database {DB}")).unwrap();
    run(platform(&pg).arg("seed"));
    let data = Dir::new("data");
    let (child, port) = common::spawn_ready(
        platform(&pg)
            .env("PLATFORM_TOKEN", TOKEN)
            .env("PLATFORM_DATA_DIR", &data.0)
            .env("PLATFORM_CLI_RELEASE_DIR", &release_dir),
    );
    let api = Api {
        child,
        origin: format!("http://127.0.0.1:{port}"),
    };

    // ---- 3. to 8. The scenario, against this Platform ----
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
    m1_onboarding(&target);
}
