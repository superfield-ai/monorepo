//! The Stage 2 (M1) acceptance test: agent onboarding end to end, in the order a person and an agent
//! live it (`platform/docs/onboarding.md`, sections 1, 2, and 5).
//!
//! 1. An operator cuts a signed `sf` release from a throwaway copy of this repository, tagged
//!    `platform/v0.0.1`. The release tool builds `sf` itself from a clean clone of that tag, and the
//!    manifest records the commit and the toolchain. The monorepo itself is never tagged.
//! 2. Platform starts with a real Postgres database and serves that release.
//! 3. A browser registers a pairing with a fresh installation key, as the bootstrap page does.
//! 4. The agent reads the pairing document, downloads the release it names, checks the signature and the
//!    digest with the `openssl` binary alone, and from then on runs only that downloaded `sf`.
//! 5. `sf pair` claims the address with a key it creates inside a real `ccsd` daemon, and `sf whoami`
//!    reads the principal.
//! 6. A replayed claim submission, a second key racing for an address, and an expired address are refused.
//! 7. An expired session is renewed with the same CCSD key, by `sf whoami` and by `sf login`.
//! 8. The browser is lost. `sf recover` moves the agent to a new browser's address, and the old address
//!    and the old browser key are refused afterwards.
//!
//! The evidence is advisory: this test runs under the developer's own UID, with a release key the test
//! made, not under a protected runner.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use common::ccsd::Ccsd;
use common::release::{
    openssl_key, openssl_sha256, openssl_verifies, release_tool, run, tagged_source_repo,
};
use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, USER};
use serde_json::Value;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const DB: &str = "onboarding";
const VERSION: &str = "0.0.1";

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let d = std::env::temp_dir().join(format!(
            "platform-m1-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }

    fn join(&self, p: &str) -> PathBuf {
        self.0.join(p)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn db(pg: &TestPg) -> Connection {
    Connection::connect(&ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: Redacted::new(pg.password.clone()),
        database: DB.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    })
    .unwrap()
}

fn platform(pg: &TestPg) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_superfield-platform"));
    cmd.env("PLATFORM_DB_HOST", pg.host)
        .env("PLATFORM_DB_PORT", pg.port.to_string())
        .env("PLATFORM_DB_USER", USER)
        .env("PLATFORM_DB_PASSWORD", &pg.password)
        .env("PLATFORM_DB_NAME", DB)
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

// ---- HTTP, as the browser and the agent speak it ----

struct Reply {
    status: u16,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

fn call(url: &str, method: &str, bearer: Option<&str>, body: Option<&Value>) -> Reply {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .redirects(0)
        .build();
    let mut req = agent.request(method, url).set("Accept", "application/json");
    if let Some(t) = bearer {
        req = req.set("Authorization", &format!("Bearer {t}"));
    }
    let res = match body {
        Some(b) => req
            .set("Content-Type", "application/json")
            .send_string(&b.to_string()),
        None => req.call(),
    };
    let res = match res {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(e) => panic!("{method} {url}: {e}"),
    };
    let status = res.status();
    let mut body = Vec::new();
    std::io::Read::read_to_end(&mut res.into_reader(), &mut body).unwrap();
    Reply { status, body }
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// The bootstrap page's part: a fresh, non-exportable browser installation key, registered.
fn browser_key() -> Vec<u8> {
    let key = melt_auth::token::generate_signing_key().unwrap();
    key.verifying_key().to_sec1_point(false).as_bytes().to_vec()
}

fn register(api: &Api, key: &[u8]) -> Reply {
    call(
        &format!("{}/v1/pairings", api.origin),
        "POST",
        None,
        Some(&serde_json::json!({ "public_key": b64(key) })),
    )
}

/// A browser pairs. Returns its key, its address, and the pairing URL the person copies.
fn browser(api: &Api) -> (Vec<u8>, String, String) {
    let key = browser_key();
    let r = register(api, &key);
    assert_eq!(r.status, 201, "{}", r.text());
    let doc = r.json();
    (
        key,
        doc["address"].as_str().unwrap().into(),
        doc["pairing_url"].as_str().unwrap().into(),
    )
}

// ---- The agent's downloaded sf ----

struct Sf {
    bin: PathBuf,
    socket: PathBuf,
}

impl Sf {
    fn run(&self, args: &[&str], state: &Path) -> Output {
        Command::new(&self.bin)
            .args(args)
            .env("SF_CCSD_SOCKET", &self.socket)
            .env("SF_STATE", state)
            .env_remove("XDG_STATE_HOME")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str], state: &Path) -> Output {
        let out = self.run(args, state);
        assert!(
            out.status.success(),
            "sf {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn refused(&self, args: &[&str], state: &Path, want: &str) {
        let out = self.run(args, state);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "sf {args:?} succeeded");
        assert!(err.contains(want), "sf {args:?}: missing {want:?} in {err}");
    }
}

fn state_of(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// The agent's part of section 2, step 1: fetch the release the pairing document names, check it with
/// openssl alone, and make it runnable. Returns the verified binary.
fn install_verified_sf(doc: &Value, into: &Dir) -> PathBuf {
    let cli = &doc["cli"];
    assert_eq!(cli["available"], true);
    assert_eq!(cli["version"], VERSION);
    let artifact = &cli["artifacts"][0];
    let fetch = |url: &str, name: &str| {
        let r = call(url, "GET", None, None);
        assert_eq!(r.status, 200, "{url}");
        std::fs::write(into.join(name), &r.body).unwrap();
        r.body
    };
    let manifest = fetch(cli["manifest_url"].as_str().unwrap(), "manifest.json");
    fetch(cli["signature_url"].as_str().unwrap(), "manifest.sig");
    // The key comes from the pairing document, not from the release directory.
    std::fs::write(into.join("key.pem"), cli["signing_key"].as_str().unwrap()).unwrap();
    let file = artifact["file"].as_str().unwrap();
    fetch(artifact["url"].as_str().unwrap(), file);

    assert!(openssl_verifies(&into.0), "the manifest signature verifies");
    let manifest: Value = serde_json::from_slice(&manifest).unwrap();
    let digest = openssl_sha256(&into.join(file));
    assert_eq!(digest, manifest["artifacts"][0]["sha256"].as_str().unwrap());
    assert_eq!(digest, artifact["sha256"].as_str().unwrap());
    let bin = into.join(file);
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

#[test]
fn m1_onboarding_end_to_end() {
    // ---- 1. A signed release from a tagged throwaway repository ----
    let work = Dir::new("work");
    let repo = work.join("repo");
    let head = tagged_source_repo(&repo, &format!("platform/v{VERSION}"));
    let key = openssl_key(&work.join("release.pem"));
    let release_dir = work.join("release");
    let made = release_tool(&repo, VERSION, &key, &release_dir);
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(release_dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["tag"], format!("platform/v{VERSION}"));
    assert_eq!(manifest["commit"], head);
    assert_eq!(manifest["build"]["commit"], head);
    assert!(manifest["build"]["rustc"]
        .as_str()
        .is_some_and(|v| v.starts_with("rustc ")));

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

    // ---- 3. A person opens the home page; the browser pairs ----
    let home = call(&format!("{}/", api.origin), "GET", None, None);
    assert_eq!(home.status, 200);
    assert!(home.text().contains("No humans allowed"));
    let (browser_a, addr_a, url_a) = browser(&api);

    // ---- 4. The agent reads the pairing document and installs the verified CLI ----
    let doc = call(&url_a, "GET", None, None).json();
    assert_eq!(doc["protocol_version"], "1");
    assert_eq!(doc["claim"]["available"], true);
    assert_eq!(doc["pairing"]["address"], addr_a.as_str());
    let downloads = Dir::new("agent-downloads");
    let bin = install_verified_sf(&doc, &downloads);
    assert_ne!(bin, PathBuf::from(env!("CARGO_BIN_EXE_sf")));
    let ccsd = Ccsd::start();
    let sf = Sf {
        bin,
        socket: ccsd.socket.clone(),
    };
    let home_dir = Dir::new("agent-home");
    let state = home_dir.join("sf/session.json");

    // ---- 5. Claim with a CCSD-held key, and read the principal ----
    sf.ok(&["pair", &url_a], &state);
    let saved = state_of(&state);
    let agent = saved["agent_id"].as_str().unwrap().to_string();
    let token = saved["token"].as_str().unwrap().to_string();
    let me = call(&format!("{}/v1/me", api.origin), "GET", Some(&token), None);
    assert_eq!(me.status, 200);
    let me = me.json();
    assert_eq!(me["agent_id"], agent.as_str());
    assert_eq!(me["pairing_address"], addr_a.as_str());
    // The agent's key lives in ccsd: the key ID in the state file names the key Platform knows.
    let key_id: [u8; 16] = URL_SAFE_NO_PAD
        .decode(saved["key_id"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    let held = ccsd.client().inspect_key(&key_id).unwrap();
    assert_eq!(me["public_key"], b64(&held.public_key).as_str());
    let who: Value =
        serde_json::from_slice(&sf.ok(&["whoami"], &state).stdout).expect("whoami prints JSON");
    assert_eq!(who["agent_id"], agent.as_str());

    // ---- 6. Replay, a conflicting key, and an expired address ----
    let mut keys = ccsd.client();
    let claim = |address: &str,
                 key: &melt_cred::ccsd::KeyInfo,
                 keys: &mut melt_cred::ccsd::CcsdClient| {
        let c = call(
            &format!("{}/v1/claims/challenges", api.origin),
            "POST",
            None,
            Some(
                &serde_json::json!({ "pairing_address": address, "public_key": b64(&key.public_key) }),
            ),
        );
        assert_eq!(c.status, 201, "{}", c.text());
        let c = c.json();
        let message = URL_SAFE_NO_PAD
            .decode(c["message"].as_str().unwrap())
            .unwrap();
        let sig = keys.sign(&key.key_id, &message).unwrap();
        serde_json::json!({
            "claim_id": c["claim_id"], "public_key": b64(&key.public_key), "signature": b64(&sig),
        })
    };
    let submit = |body: &Value| {
        call(
            &format!("{}/v1/claims", api.origin),
            "POST",
            None,
            Some(body),
        )
    };

    // A replayed submission names the recorded agent and issues no credential.
    let (_, addr_c, _) = browser(&api);
    let k1 = keys.create_key().unwrap();
    let body = claim(&addr_c, &k1, &mut keys);
    let first = submit(&body);
    assert_eq!(first.status, 201, "{}", first.text());
    let first_agent = first.json()["principal"]["agent_id"].clone();
    let replay = submit(&body);
    assert_eq!(replay.status, 409);
    assert_eq!(replay.json()["error"], "claim_already_completed");
    assert_eq!(replay.json()["agent_id"], first_agent);
    assert!(!replay.text().contains("token"), "{}", replay.text());

    // Two keys race for one address. The first valid claim wins; the other loses.
    let (_, addr_d, _) = browser(&api);
    let (k2, k3) = (keys.create_key().unwrap(), keys.create_key().unwrap());
    let (body2, body3) = (
        claim(&addr_d, &k2, &mut keys),
        claim(&addr_d, &k3, &mut keys),
    );
    assert_eq!(submit(&body2).status, 201);
    let lost = submit(&body3);
    assert_eq!(lost.status, 409);
    assert_eq!(lost.json()["error"], "conflicting_key");
    // The signed CLI is refused too: the address is spent.
    sf.refused(
        &["pair", &format!("{}/{addr_d}", api.origin)],
        &home_dir.join("d/session.json"),
        "already claimed",
    );

    // An expired address is refused, and never revived.
    let (_, addr_e, url_e) = browser(&api);
    db(&pg)
        .batch_execute(&format!(
            "update pairings set expires_at = 1 where address = '{addr_e}'"
        ))
        .unwrap();
    let gone = call(&url_e, "GET", None, None);
    assert_eq!(gone.status, 410);
    assert_eq!(gone.json()["error"], "pairing_address_expired");
    sf.refused(
        &["pair", &url_e],
        &home_dir.join("e/session.json"),
        "expired",
    );
    assert!(!home_dir.join("e/session.json").exists());

    // ---- 7. The session expires and is renewed with the same CCSD key ----
    let mut expired = state_of(&state);
    expired["expires_at"] = 1.into();
    std::fs::write(&state, expired.to_string()).unwrap();
    let renewed = sf.ok(&["whoami"], &state);
    assert!(String::from_utf8_lossy(&renewed.stderr).contains("renewed"));
    let token2 = state_of(&state)["token"].as_str().unwrap().to_string();
    assert_ne!(token2, token);
    let me2 = call(&format!("{}/v1/me", api.origin), "GET", Some(&token2), None);
    assert_eq!(me2.status, 200);
    assert_eq!(me2.json()["agent_id"], agent.as_str());
    sf.ok(&["login"], &state);
    let token3 = state_of(&state)["token"].as_str().unwrap().to_string();
    assert_ne!(token3, token2);
    assert_eq!(
        call(&format!("{}/v1/me", api.origin), "GET", Some(&token3), None).status,
        200
    );

    // ---- 8. The browser is lost: recover onto a new browser ----
    let (_, addr_b, url_b) = browser(&api);
    let out = sf.ok(&["recover", &url_b], &state);
    assert!(String::from_utf8_lossy(&out.stdout).contains(&addr_b));
    let after = call(&format!("{}/v1/me", api.origin), "GET", Some(&token3), None).json();
    assert_eq!(after["agent_id"], agent.as_str(), "the agent keeps its ID");
    assert_eq!(after["public_key"], me["public_key"], "and its CCSD key");
    assert_eq!(after["pairing_address"], addr_b.as_str());
    // The old address and the old browser key are refused afterwards.
    let old = call(&url_a, "GET", None, None);
    assert_eq!(old.status, 410);
    assert_eq!(old.json()["error"], "pairing_address_revoked");
    let again = register(&api, &browser_a);
    assert_eq!(again.status, 410);
    assert_eq!(again.json()["error"], "pairing_address_revoked");
    sf.refused(
        &["pair", &url_a],
        &home_dir.join("a/session.json"),
        "revoked",
    );
    let who: Value = serde_json::from_slice(&sf.ok(&["whoami"], &state).stdout).unwrap();
    assert_eq!(who["pairing_address"], addr_b.as_str());
}
