//! Recovery after losing every agent key (`platform-key-loss-recovery`; `platform/docs/onboarding.md`, "Recovery
//! after losing every agent key"). Real API, worker, PostgreSQL, CCSD daemons, `sf`, browsers, and Git.
//!
//! Acceptance criteria:
//! 1. Restore organization access only through a fresh tenant/target-key-bound proof using the registered recovery
//!    keys, preserving tenant projects/data and atomically retiring superseded access.
//! 2. No support/operator assertion, payment evidence or ordinary browser session bypasses recovery keys; losing all
//!    enrolled agent keys and recovery keys remains unrecoverable. Keep existing enrolled-agent browser recovery as
//!    its separately tested flow (`onboarding_acceptance.rs` runs `sf recover`).
//!
//! Test plan: lose all enrolled agent keys in a real tenant fixture, restore using recovery proof and a new CCSD key,
//! replay an old proof, and attempt support-only recovery without recovery keys. Defeat run: accept a support
//! override, or leave a superseded session active, and show this journey detects the unauthorized access.
//!
//! The evidence is advisory: it runs under the developer's own UID.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use common::browser::{self, Browser};
use common::ccsd::Ccsd;
use melt_core::Redacted;
use melt_cred::ccsd::SIGN_DOMAIN;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use serde_json::{json, Value};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const MEMBER_GRANTS: [&str; 4] = ["agent:self", "git:read", "git:write", "repo:create"];
const LINK: &str = "kKkKkKkKkKkKkKkKkKkKkKkKkKkKkKkKkKkKkKkKkKk";

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let d = Path::new(
            &*std::env::current_exe()
                .unwrap()
                .ancestors()
                .nth(3)
                .unwrap()
                .join("tmp")
                .to_str()
                .unwrap()
                .to_owned()
                .leak(),
        )
        .join(format!(
            "keyloss-{tag}-{}-{}",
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
    db: Connection,
    _dir: Dir,
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn platform(pg: &TestPg, db: &str, dir: &Path) -> Command {
    let mut cmd = Command::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    );
    cmd.env("PLATFORM_TOKEN", TOKEN)
        .env("PLATFORM_DATA_DIR", dir.join("data"))
        .env_remove("PLATFORM_PUBLIC_ORIGIN")
        // Every agent, browser and owner in these journeys is one peer, 127.0.0.1, and a journey makes more open-route
        // calls than one source's default budget. The limit itself is tested in `tests/claims.rs`.
        .env("PLATFORM_OPEN_ROUTE_RATE", "100000")
        .env("MELT_DB_HOST", pg.host)
        .env("MELT_DB_PORT", pg.port.to_string())
        .env("MELT_DB_USER", USER)
        .env("MELT_DB_CREDENTIALS", "ccsd-env-lower-security")
        .env("MELT_DB_PASSWORD", &pg.password)
        .env("MELT_DB_NAME", db)
        .env(
            "PLATFORM_DB_TIMEOUT_SECS",
            melt_runtime::testpg::CLIENT_TIMEOUT.as_secs().to_string(),
        )
        .stderr(Stdio::null());
    cmd
}

fn start_api(pg: &TestPg, db: &str) -> Api {
    let dir = Dir::new("api");
    Connection::connect(&opts(pg, DATABASE))
        .unwrap()
        .batch_execute(&format!("create database {db}"))
        .unwrap();
    let out = platform(pg, db, &dir.0).arg("seed").output().unwrap();
    assert!(
        out.status.success(),
        "seed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // A price catalog, so the tenant's billing page has a currency to show.
    let prices = dir.0.join("prices.json");
    std::fs::write(
        &prices,
        r#"{"version":1,"currency":"USD","prices":[{"service":"dave","unit":"reply","unit_price_minor":1}]}"#,
    )
    .unwrap();
    let out = platform(pg, db, &dir.0)
        .args(["prices", "load", prices.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "prices: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (child, port) = common::spawn_ready(&mut platform(pg, db, &dir.0));
    Api {
        child,
        origin: format!("http://127.0.0.1:{port}"),
        db: Connection::connect(&opts(pg, db)).unwrap(),
        _dir: dir,
    }
}

#[derive(Debug)]
struct Reply {
    status: u16,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }

    fn error(&self) -> String {
        self.json()["error"].as_str().unwrap_or("").to_string()
    }
}

/// One call with an optional bearer token and an optional cookie.
fn call_with(
    api: &Api,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    cookie: Option<&str>,
    body: Option<&Value>,
) -> Reply {
    let mut req =
        ureq::request(method, &format!("{}{path}", api.origin)).set("Accept", "application/json");
    if let Some(t) = bearer {
        req = req.set("Authorization", &format!("Bearer {t}"));
    }
    if let Some(c) = cookie {
        req = req.set("Cookie", c);
    }
    let res = match body {
        Some(b) => req
            .set("Content-Type", "application/json")
            .send_string(&b.to_string()),
        None => req.call(),
    };
    let res = match res {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(e) => panic!("{method} {path}: {e}"),
    };
    Reply {
        status: res.status(),
        body: res.into_string().unwrap(),
    }
}

fn call(api: &Api, method: &str, path: &str, bearer: Option<&str>, body: Option<&Value>) -> Reply {
    call_with(api, method, path, bearer, None, body)
}

fn sf(args: &[&str], socket: &Path, state: &Path) -> Output {
    Command::new(&*std::env::var("CARGO_BIN_EXE_sf").unwrap().leak())
        .args(args)
        .env("SF_CCSD_SOCKET", socket)
        .env("SF_STATE", state)
        .env_remove("XDG_STATE_HOME")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn sf_ok(args: &[&str], socket: &Path, state: &Path) -> String {
    let out = sf(args, socket, state);
    assert!(
        out.status.success(),
        "sf {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn sf_err(args: &[&str], socket: &Path, state: &Path) -> String {
    let out = sf(args, socket, state);
    assert!(
        !out.status.success(),
        "sf {args:?} must fail: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn whoami(socket: &Path, state: &Path) -> Value {
    serde_json::from_str(&sf_ok(&["whoami"], socket, state)).unwrap()
}

fn token_of(state: &Path) -> String {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(state).unwrap()).unwrap();
    doc["token"].as_str().unwrap().to_string()
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn public_of(key: &SigningKey) -> String {
    b64(key.verifying_key().to_sec1_point(false).as_bytes())
}

fn new_key() -> SigningKey {
    melt_auth::token::generate_signing_key().unwrap()
}

/// Sign as CCSD and `sf` sign: the domain prefix, then the challenge bytes, low S.
fn sign(key: &SigningKey, message_b64: &str) -> String {
    let mut bytes = SIGN_DOMAIN.to_vec();
    bytes.extend(URL_SAFE_NO_PAD.decode(message_b64).unwrap());
    let sig: Signature = key.sign(&bytes);
    b64(&sig.normalize_s().to_bytes())
}

/// An offline recovery key made by `sf recovery-key generate`, and the key read back from its file.
fn generate_recovery_key(path: &Path, socket: &Path, state: &Path) -> (String, SigningKey) {
    use p256::pkcs8::DecodePrivateKey;
    let out = sf_ok(
        &["recovery-key", "generate", "--out", path.to_str().unwrap()],
        socket,
        state,
    );
    let public = out
        .lines()
        .find_map(|l| l.strip_prefix("public key: "))
        .unwrap()
        .trim()
        .to_string();
    let key = SigningKey::from_pkcs8_pem(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(public_of(&key), public);
    (public, key)
}

/// A recovery key `sf` wrote, read back from its file.
fn read_recovery_key(path: &Path) -> SigningKey {
    use p256::pkcs8::DecodePrivateKey;
    SigningKey::from_pkcs8_pem(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// A fresh browser pairing: the browser, its address, and its pairing URL.
fn pairing(api: &Api) -> (Browser, String, String) {
    let browser = Browser::new();
    let (address, url) = browser.pair(&api.origin);
    (browser, address, url)
}

/// `POST /v1/recovery-keys/challenges` for `action` (`enroll` or `restore`), approving `new_key`.
fn approval(api: &Api, action: &str, tenant: &str, owner_public: &str, new_key: &str) -> Reply {
    call(
        api,
        "POST",
        "/v1/recovery-keys/challenges",
        None,
        Some(&json!({
            "tenant_id": tenant,
            "action": action,
            "public_key": owner_public,
            "target_public_key": new_key,
        })),
    )
}

/// The new agent's challenge: `/v1/organization-restores/challenges` or `/v1/agent-enrollments/challenges`.
fn agent_challenge(api: &Api, path: &str, tenant: &str, address: &str, key: &str) -> Reply {
    call(
        api,
        "POST",
        path,
        None,
        Some(&json!({ "tenant_id": tenant, "pairing_address": address, "public_key": key })),
    )
}

const RESTORE_CHALLENGES: &str = "/v1/organization-restores/challenges";
const RESTORES: &str = "/v1/organization-restores";
const ENROLL_CHALLENGES: &str = "/v1/agent-enrollments/challenges";
const ENROLLMENTS: &str = "/v1/agent-enrollments";

fn agent_proof(challenge: &Value, agent: &SigningKey) -> Value {
    json!({
        "id": challenge["challenge_id"],
        "public_key": public_of(agent),
        "signature": sign(agent, challenge["message"].as_str().unwrap()),
    })
}

/// A `{"challenge_id", "public_key", "signature"}` proof over `challenge`, whose ID is under `id_field`.
fn agent_proof_as(challenge: &Value, agent: &SigningKey, id_field: &str) -> Value {
    json!({
        "challenge_id": challenge[id_field],
        "public_key": public_of(agent),
        "signature": sign(agent, challenge["message"].as_str().unwrap()),
    })
}

/// One complete, correctly signed submission body.
fn submission(
    tenant: &str,
    approval: &Value,
    owner: &SigningKey,
    challenge: &Value,
    agent: &SigningKey,
) -> Value {
    json!({
        "tenant_id": tenant,
        "owner_proof": {
            "challenge_id": approval["challenge_id"],
            "public_key": public_of(owner),
            "signature": sign(owner, approval["message"].as_str().unwrap()),
        },
        "agent_proof": agent_proof(challenge, agent),
    })
}

fn count(api: &mut Api, sql: &str, tenant: &str) -> usize {
    api.db.query(sql, &[Some(tenant)]).unwrap().rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap()
}

fn live_agents(api: &mut Api, tenant: &str) -> usize {
    count(
        api,
        "select count(*)::text from agents where tenant_id = $1::uuid and retired_at is null",
        tenant,
    )
}

fn restores(api: &mut Api, tenant: &str) -> usize {
    count(
        api,
        "select count(*)::text from organization_restores where tenant_id = $1::uuid",
        tenant,
    )
}

fn sorted_grants(me: &Value) -> Vec<String> {
    let mut g: Vec<String> = me["grants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    g.sort();
    g
}

fn git(token: Option<&str>, args: &[&str]) -> Output {
    let mut cmd = Command::new("git");
    if let Some(t) = token {
        cmd.arg("-c")
            .arg(format!("http.extraHeader=Authorization: Bearer {t}"));
    }
    cmd.args(["-c", "user.email=test@example.com", "-c", "user.name=Test"])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn git_ok(token: Option<&str>, args: &[&str]) -> String {
    let out = git(token, args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit(dir: &Path, name: &str) -> String {
    let d = dir.to_str().unwrap();
    if !dir.join(".git").exists() {
        git_ok(None, &["init", "-q", "-b", "main", d]);
    }
    std::fs::write(dir.join(name), format!("{name}\n")).unwrap();
    git_ok(None, &["-C", d, "add", name]);
    git_ok(None, &["-C", d, "commit", "-qm", name]);
    git_ok(None, &["-C", d, "rev-parse", "HEAD"])
}

/// What one agent session can reach: `GET /v1/me`, the project list, the billing ledger, `git ls-remote` of the
/// tenant's repository, and creating a repository. A live session reaches all four; a superseded one reaches none.
#[derive(Debug, PartialEq, Eq)]
struct Reach {
    me: u16,
    projects: u16,
    ledger: u16,
    git: bool,
    create_repo: u16,
}

fn reach(api: &Api, token: &str, tenant: &str) -> Reach {
    let url = format!("{}/git/{tenant}/app.git", api.origin);
    Reach {
        me: call(api, "GET", "/v1/me", Some(token), None).status,
        projects: call(api, "GET", "/v1/projects", Some(token), None).status,
        ledger: call(api, "GET", "/v1/billing/ledger", Some(token), None).status,
        git: git(Some(token), &["ls-remote", &url]).status.success(),
        create_repo: call(
            api,
            "POST",
            "/v1/repos",
            Some(token),
            Some(
                &json!({ "name": format!("r{}", &uuid::Uuid::new_v4().simple().to_string()[..8]) }),
            ),
        )
        .status,
    }
}

fn assert_superseded(api: &Api, token: &str, tenant: &str, who: &str) {
    let r = reach(api, token, tenant);
    assert!(
        r.me == 404
            && r.projects / 100 == 4
            && r.ledger / 100 == 4
            && !r.git
            && r.create_repo / 100 == 4,
        "the superseded session of {who} still reaches the tenant: {r:?}"
    );
}

/// A tenant with an owner recovery key, a first agent paired with `sf pair`, a second enrolled with `sf agent
/// enroll`, and a third enrolled through the raw protocol with a key this test holds, standing in for a copy of a
/// lost key. The first agent pushed a repository and made a project.
struct Org {
    tenant: String,
    owner_file: PathBuf,
    owner_public: String,
    owner: SigningKey,
    owner_fingerprint: String,
    states: Vec<PathBuf>,
    agents: Vec<String>,
    browsers: Vec<(Browser, String)>,
    lost_copy: SigningKey,
    project: String,
    head: String,
}

fn found_org(api: &mut Api, home: &Dir, ccsds: &[&Ccsd; 2]) -> Org {
    let state_a = home.0.join("a").join("session.json");
    let (browser_a, address_a, url) = pairing(api);
    // The first claim binds the owner's recovery key, which `sf pair` writes to `owner_file`. The owner key is
    // read back from the file the claim bound.
    let owner_file = home.0.join("owner.key");
    sf_ok(
        &["pair", &url, "--recovery-key", owner_file.to_str().unwrap()],
        &ccsds[0].socket,
        &state_a,
    );
    let owner = read_recovery_key(&owner_file);
    let owner_public = public_of(&owner);
    let me = whoami(&ccsds[0].socket, &state_a);
    let tenant = me["tenant_id"].as_str().unwrap().to_string();
    assert_eq!(me["recovery_ready"], true);
    let owner_fingerprint = me["recovery_key_fingerprint"].as_str().unwrap().to_string();

    let state_b = home.0.join("b").join("session.json");
    let (browser_b, address_b, url_b) = pairing(api);
    sf_ok(
        &[
            "agent",
            "enroll",
            &url_b,
            "--key",
            owner_file.to_str().unwrap(),
            "--tenant",
            &tenant,
        ],
        &ccsds[1].socket,
        &state_b,
    );
    let me_b = whoami(&ccsds[1].socket, &state_b);

    let lost_copy = new_key();
    let (_, address_x, _) = pairing(api);
    let a = approval(
        api,
        "enroll",
        &tenant,
        &owner_public,
        &public_of(&lost_copy),
    )
    .json();
    let c = agent_challenge(
        api,
        ENROLL_CHALLENGES,
        &tenant,
        &address_x,
        &public_of(&lost_copy),
    )
    .json();
    let r = call(
        api,
        "POST",
        ENROLLMENTS,
        None,
        Some(&submission(&tenant, &a, &owner, &c, &lost_copy)),
    );
    assert_eq!(r.status, 201, "{}", r.body);
    let x_id = r.json()["principal"]["agent_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Tenant data: a repository with a commit, and a project that names it.
    let token_a = token_of(&state_a);
    let r = call(
        api,
        "POST",
        "/v1/repos",
        Some(&token_a),
        Some(&json!({ "name": "app" })),
    );
    assert_eq!(r.status, 201, "{}", r.body);
    let work = home.0.join("work");
    let head = commit(&work, "README");
    git_ok(
        Some(&token_a),
        &[
            "-C",
            work.to_str().unwrap(),
            "push",
            "-q",
            &format!("{}/git/{tenant}/app.git", api.origin),
            "HEAD:refs/heads/main",
        ],
    );
    let p = call(
        api,
        "POST",
        "/v1/projects",
        Some(&token_a),
        Some(&json!({ "name": "shop" })),
    );
    assert_eq!(p.status, 201, "{}", p.body);
    let project = p.json()["project_id"].as_str().unwrap().to_string();
    let r = call(
        api,
        "POST",
        &format!("/v1/projects/{project}/repos"),
        Some(&token_a),
        Some(&json!({ "repository": "app" })),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    // The tenant's billing page.
    api.db
        .batch_execute(&format!(
            "insert into billing_links (billing_id, tenant_id) values ('{LINK}', '{tenant}')"
        ))
        .unwrap();
    assert_eq!(live_agents(api, &tenant), 3);

    Org {
        tenant,
        owner_file,
        owner_public,
        owner,
        owner_fingerprint,
        agents: vec![
            me["agent_id"].as_str().unwrap().to_string(),
            me_b["agent_id"].as_str().unwrap().to_string(),
            x_id,
        ],
        states: vec![state_a, state_b],
        browsers: vec![(browser_a, address_a), (browser_b, address_b)],
        lost_copy,
        project,
        head,
    }
}

#[test]
fn losing_every_agent_key_restores_only_through_the_recovery_key() {
    let pg = melt_runtime::testpg::start();
    let mut api = start_api(&pg, "key_loss_restore");
    let home = Dir::new("restore");
    let (mut ccsd_a, mut ccsd_b, ccsd_c) = (Ccsd::start(), Ccsd::start(), Ccsd::start());
    let org = found_org(&mut api, &home, &[&ccsd_a, &ccsd_b]);
    let tenant = org.tenant.clone();
    let page = format!("{}/billing/{LINK}", api.origin);

    // Before the loss every agent reaches the tenant, and the first agent's browser opens the billing page.
    let tokens: Vec<String> = org.states.iter().map(|s| token_of(s)).collect();
    for t in &tokens {
        let r = reach(&api, t, &tenant);
        assert_eq!(
            (r.me, r.projects, r.ledger, r.git),
            (200, 200, 200, true),
            "{r:?}"
        );
    }
    let cookie_a = org.browsers[0].0.prove(&api.origin).unwrap();
    assert_eq!(
        browser::call(&page, "GET", Some(&cookie_a), None).status,
        200
    );

    // Every agent key is lost: both CCSD daemons come back empty, and `sf` can no longer renew either session.
    // The old session tokens stay in this test, standing in for copies an attacker kept.
    ccsd_a.restart();
    ccsd_b.restart();
    for (ccsd, state) in [(&ccsd_a, &org.states[0]), (&ccsd_b, &org.states[1])] {
        let err = sf_err(&["login"], &ccsd.socket, state);
        assert!(err.contains("no longer holds the key"), "{err}");
    }

    // ---- Criterion 2: nothing but the recovery key restores access ----
    let replacement = new_key();
    let (_, spare, _) = pairing(&api);
    let c = agent_challenge(
        &api,
        RESTORE_CHALLENGES,
        &tenant,
        &spare,
        &public_of(&replacement),
    );
    assert_eq!(c.status, 201, "{}", c.body);
    let c = c.json();
    let only_agent = json!({ "tenant_id": tenant, "agent_proof": agent_proof(&c, &replacement) });
    // A support or operator assertion: a field the request does not define, sent with the operator's bootstrap token
    // and with an operator token minted from it.
    let minted = call(
        &api,
        "POST",
        "/v1/tokens",
        Some(TOKEN),
        Some(&json!({ "sub": "support", "scopes": ["repo:create", "git:read", "git:write"] })),
    );
    assert_eq!(minted.status, 201, "{}", minted.body);
    let minted = minted.json()["token"].as_str().unwrap().to_string();
    let mut support = only_agent.clone();
    support["support_override"] =
        json!({ "operator": "support", "ticket": "T-1", "approved": true });
    for bearer in [Some(TOKEN), Some(minted.as_str()), None] {
        let r = call(&api, "POST", RESTORES, bearer, Some(&support));
        assert_eq!(r.status, 400, "a support assertion: {}", r.body);
    }
    // Payment evidence: the tenant has paid, and the body says so.
    let mut paid = only_agent.clone();
    paid["payment"] = json!({ "provider": "mock", "billing_id": LINK, "amount_minor": 500 });
    let r = call(&api, "POST", RESTORES, None, Some(&paid));
    assert_eq!(r.status, 400, "payment evidence: {}", r.body);
    // An ordinary browser session that holds the tenant's billing role, and an agent session.
    let r = call_with(
        &api,
        "POST",
        RESTORES,
        None,
        Some(&cookie_a),
        Some(&only_agent),
    );
    assert_eq!(r.status, 400, "a billing browser session: {}", r.body);
    let r = call(&api, "POST", RESTORES, Some(&tokens[1]), Some(&only_agent));
    assert_eq!(r.status, 400, "an agent session: {}", r.body);
    // Support's own key is no owner key: no restore approval, and no provisioning, which is bound at the claim.
    let support_key = new_key();
    let r = approval(
        &api,
        "restore",
        &tenant,
        &public_of(&support_key),
        &public_of(&replacement),
    );
    assert_eq!(r.status, 401, "{}", r.body);
    assert_eq!(r.error(), "key_mismatch");
    let r = call(
        &api,
        "POST",
        "/v1/recovery-keys/challenges",
        Some(TOKEN),
        Some(
            &json!({ "tenant_id": tenant, "action": "provision", "public_key": public_of(&support_key) }),
        ),
    );
    // `provision` is no action: it is an unknown action like any other.
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(r.error(), "unknown_action");
    // Defeat target: support signs a real restore approval for the owner's key. The proof fails and is audited.
    let a = approval(
        &api,
        "restore",
        &tenant,
        &org.owner_public,
        &public_of(&replacement),
    )
    .json();
    let mut forged = submission(&tenant, &a, &org.owner, &c, &replacement);
    forged["owner_proof"]["signature"] = json!(sign(&support_key, a["message"].as_str().unwrap()));
    let r = call(&api, "POST", RESTORES, None, Some(&forged));
    assert_eq!(
        r.status, 401,
        "a support signature over the owner's approval: {}",
        r.body
    );
    assert_eq!(live_agents(&mut api, &tenant), 3);
    assert_eq!(restores(&mut api, &tenant), 0);

    // ---- Criterion 1: the owner restores with the recovery key and a new CCSD key ----
    let state_c = home.0.join("c").join("session.json");
    let (browser_c, address_c, url_c) = pairing(&api);
    let out = sf_ok(
        &[
            "agent",
            "restore",
            &url_c,
            "--key",
            org.owner_file.to_str().unwrap(),
            "--tenant",
            &tenant,
        ],
        &ccsd_c.socket,
        &state_c,
    );
    assert!(out.starts_with("restored: agent "), "{out}");
    let me_c = whoami(&ccsd_c.socket, &state_c);
    let agent_c = me_c["agent_id"].as_str().unwrap().to_string();
    assert_eq!(
        me_c["tenant_id"].as_str().unwrap(),
        tenant,
        "the tenant is kept"
    );
    assert_eq!(me_c["pairing_address"].as_str().unwrap(), address_c);
    assert_eq!(me_c["role"], "member", "the new agent holds no ownership");
    assert_eq!(sorted_grants(&me_c), MEMBER_GRANTS);
    assert_eq!(
        me_c["recovery_key_fingerprint"].as_str().unwrap(),
        org.owner_fingerprint,
        "the recovery key stays the tenant's only owner authority"
    );
    assert!(!org.agents.contains(&agent_c));
    let mut retired: Vec<&str> = out
        .lines()
        .find_map(|l| l.strip_prefix("retired agents: "))
        .unwrap()
        .split(',')
        .collect();
    retired.sort();
    let mut lost: Vec<&str> = org.agents.iter().map(String::as_str).collect();
    lost.sort();
    assert_eq!(retired, lost, "every agent of the tenant is retired");

    // Tenant data is preserved: the new agent sees the project and fetches the same commit, and pushes another.
    let token_c = token_of(&state_c);
    let projects = call(&api, "GET", "/v1/projects", Some(&token_c), None);
    assert_eq!(projects.status, 200, "{}", projects.body);
    assert!(projects.body.contains(&org.project), "{}", projects.body);
    let clone = home.0.join("clone");
    let url = format!("{}/git/{tenant}/app.git", api.origin);
    git_ok(
        Some(&token_c),
        &["clone", "-q", &url, clone.to_str().unwrap()],
    );
    assert_eq!(
        git_ok(None, &["-C", clone.to_str().unwrap(), "rev-parse", "HEAD"]),
        org.head
    );
    commit(&clone, "AFTER");
    git_ok(
        Some(&token_c),
        &[
            "-C",
            clone.to_str().unwrap(),
            "push",
            "-q",
            &url,
            "HEAD:refs/heads/main",
        ],
    );

    // Superseded access is retired, all of it, in the one transaction.
    for (t, who) in tokens.iter().zip(["the first agent", "the second agent"]) {
        assert_superseded(&api, t, &tenant, who);
    }
    let x = public_of(&org.lost_copy);
    // The open challenge routes answer a retired key as they answer an unknown one, and its proof gets nothing.
    let r = call(
        &api,
        "POST",
        "/v1/sessions/challenges",
        None,
        Some(&json!({ "public_key": x })),
    );
    assert_eq!(r.status, 201, "{}", r.body);
    let r = call(
        &api,
        "POST",
        "/v1/sessions",
        None,
        Some(&agent_proof_as(&r.json(), &org.lost_copy, "challenge_id")),
    );
    assert_eq!(
        r.status, 404,
        "a copy of a lost key renews nothing: {}",
        r.body
    );
    assert!(!r.body.contains("token"), "{}", r.body);
    let (_, fresh, _) = pairing(&api);
    let r = call(
        &api,
        "POST",
        "/v1/recoveries/challenges",
        None,
        Some(&json!({ "public_key": x, "pairing_address": fresh })),
    );
    assert_eq!(r.status, 201, "{}", r.body);
    let r = call(
        &api,
        "POST",
        "/v1/recoveries",
        None,
        Some(&agent_proof_as(&r.json(), &org.lost_copy, "challenge_id")),
    );
    assert_eq!(r.status, 401, "nor runs a browser recovery: {}", r.body);
    // Nor enrolls again, nor becomes a replacement: each challenge is issued as for any key, and the submission,
    // with the owner's proof, refuses it.
    let enroll = approval(&api, "enroll", &tenant, &org.owner_public, &x).json();
    let c = agent_challenge(&api, ENROLL_CHALLENGES, &tenant, &fresh, &x);
    assert_eq!(c.status, 201, "{}", c.body);
    let r = call(
        &api,
        "POST",
        ENROLLMENTS,
        None,
        Some(&submission(
            &tenant,
            &enroll,
            &org.owner,
            &c.json(),
            &org.lost_copy,
        )),
    );
    assert_eq!(r.status, 409, "nor enrolls again: {}", r.body);
    assert_eq!(r.error(), "already_enrolled");
    let restore = approval(&api, "restore", &tenant, &org.owner_public, &x);
    assert_eq!(restore.status, 201, "{}", restore.body);
    let c = agent_challenge(&api, RESTORE_CHALLENGES, &tenant, &fresh, &x);
    assert_eq!(c.status, 201, "{}", c.body);
    let r = call(
        &api,
        "POST",
        RESTORES,
        None,
        Some(&submission(
            &tenant,
            &restore.json(),
            &org.owner,
            &c.json(),
            &org.lost_copy,
        )),
    );
    assert_eq!(r.status, 409, "nor becomes a replacement: {}", r.body);
    assert_eq!(r.error(), "already_enrolled");
    for (browser, address) in &org.browsers {
        let r = browser::call(&format!("{}/{address}", api.origin), "GET", None, None);
        assert_eq!(r.status, 410, "{}", r.body);
        let err = browser.prove(&api.origin).unwrap_err();
        assert_eq!(err.status, 410, "{}", err.body);
    }
    let r = browser::call(&page, "GET", Some(&cookie_a), None);
    assert_ne!(
        r.status, 200,
        "the old browser's cookie opens no billing page"
    );
    let cookie_c = browser_c.prove(&api.origin).unwrap();
    assert_eq!(
        browser::call(&page, "GET", Some(&cookie_c), None).status,
        200
    );
    assert_eq!(live_agents(&mut api, &tenant), 1);
    let row = &api
        .db
        .query(
            "select agent_id::text, retired_agents, owner_key_fingerprint from organization_restores
             where tenant_id = $1::uuid",
            &[Some(&tenant)],
        )
        .unwrap()
        .rows[0];
    assert_eq!(row[0].as_deref(), Some(agent_c.as_str()));
    assert_eq!(row[2].as_deref(), Some(org.owner_fingerprint.as_str()));
    let mut recorded: Vec<&str> = row[1].as_deref().unwrap().split(',').collect();
    recorded.sort();
    assert_eq!(recorded, lost);

    // ---- Replay and binding: an old proof restores nothing ----
    // A second restoration through the raw protocol, then the same submission again.
    let d = new_key();
    let (_, address_d, _) = pairing(&api);
    let a = approval(&api, "restore", &tenant, &org.owner_public, &public_of(&d)).json();
    let cd = agent_challenge(
        &api,
        RESTORE_CHALLENGES,
        &tenant,
        &address_d,
        &public_of(&d),
    )
    .json();
    // The agent's challenge names its purpose, the tenant, and the address, inside melt-auth's framing.
    let message = String::from_utf8_lossy(
        &URL_SAFE_NO_PAD
            .decode(cd["message"].as_str().unwrap())
            .unwrap(),
    )
    .into_owned();
    assert!(
        message.contains("superfield-organization-restore\norigin=")
            && message.contains(&format!("\ntenant={tenant}\naddress={address_d}")),
        "{message}"
    );
    let body = submission(&tenant, &a, &org.owner, &cd, &d);
    let r = call(&api, "POST", RESTORES, None, Some(&body));
    assert_eq!(r.status, 201, "{}", r.body);
    let doc = r.json();
    assert_eq!(doc["retired_agents"], json!([agent_c]));
    assert_eq!(doc["revoked_addresses"], json!([address_c]));
    let token_d = doc["session"]["token"].as_str().unwrap().to_string();
    assert_superseded(&api, &token_c, &tenant, "the first replacement");
    let r = call(&api, "POST", RESTORES, None, Some(&body));
    assert_eq!(r.status, 409, "a replayed restoration: {}", r.body);
    assert_eq!(r.error(), "challenge_already_used");
    // The spent approval named `d`, which is an agent now: it gets no new agent challenge, and with another key's
    // fresh challenge it is a substitution.
    let (_, address_e, _) = pairing(&api);
    let r = agent_challenge(
        &api,
        RESTORE_CHALLENGES,
        &tenant,
        &address_e,
        &public_of(&d),
    );
    // The open route answers an agent's key as it answers any other; a fresh approval for it is refused at the
    // submission, after both proofs, and restores nothing.
    assert_eq!(r.status, 201, "{}", r.body);
    let again = approval(&api, "restore", &tenant, &org.owner_public, &public_of(&d)).json();
    let refused = call(
        &api,
        "POST",
        RESTORES,
        None,
        Some(&submission(&tenant, &again, &org.owner, &r.json(), &d)),
    );
    assert_eq!(refused.status, 409, "{}", refused.body);
    assert_eq!(refused.error(), "already_enrolled");
    let e = new_key();
    let ce = agent_challenge(
        &api,
        RESTORE_CHALLENGES,
        &tenant,
        &address_e,
        &public_of(&e),
    )
    .json();
    let r = call(
        &api,
        "POST",
        RESTORES,
        None,
        Some(&submission(&tenant, &a, &org.owner, &ce, &e)),
    );
    assert_eq!(r.status, 401, "an approval for another key: {}", r.body);
    assert_eq!(r.error(), "substituted_key");
    // An approval for `e` that is an enrollment, not a restoration, and a restoration approval spent elsewhere.
    let enroll = approval(&api, "enroll", &tenant, &org.owner_public, &public_of(&e)).json();
    let r = call(
        &api,
        "POST",
        RESTORES,
        None,
        Some(&submission(&tenant, &enroll, &org.owner, &ce, &e)),
    );
    assert_eq!(r.status, 401, "{}", r.body);
    assert_eq!(r.error(), "not_a_restore_approval");
    let ae = approval(&api, "restore", &tenant, &org.owner_public, &public_of(&e)).json();
    let r = call(
        &api,
        "POST",
        ENROLLMENTS,
        None,
        Some(&submission(&tenant, &ae, &org.owner, &ce, &e)),
    );
    assert_eq!(
        r.status, 401,
        "a restoration challenge is no enrollment: {}",
        r.body
    );
    let r = call(
        &api,
        "POST",
        "/v1/recovery-keys",
        None,
        Some(&json!({
            "challenge_id": ae["challenge_id"],
            "public_key": org.owner_public,
            "signature": sign(&org.owner, ae["message"].as_str().unwrap()),
        })),
    );
    assert_eq!(r.status, 400, "{}", r.body);
    // An approval bound to this tenant does not restore another.
    let mut cross = submission(&tenant, &ae, &org.owner, &ce, &e);
    cross["tenant_id"] = json!(uuid::Uuid::new_v4().to_string());
    let r = call(&api, "POST", RESTORES, None, Some(&cross));
    assert_eq!(r.status, 401, "{}", r.body);
    assert_eq!(r.error(), "tenant_mismatch");
    // A fresh proof by a key that stopped being the registered recovery key restores nothing: rotate it, then submit
    // the approval it signed before.
    let next_file = home.0.join("next.key");
    generate_recovery_key(&next_file, &ccsd_c.socket, &state_c);
    sf_ok(
        &[
            "recovery-key",
            "rotate",
            "--current-key",
            org.owner_file.to_str().unwrap(),
            "--new-key",
            next_file.to_str().unwrap(),
            "--tenant",
            &tenant,
            "--origin",
            &api.origin,
        ],
        &ccsd_c.socket,
        &state_c,
    );
    let r = call(
        &api,
        "POST",
        RESTORES,
        None,
        Some(&submission(&tenant, &ae, &org.owner, &ce, &e)),
    );
    assert_eq!(r.status, 401, "a superseded recovery key: {}", r.body);
    assert_eq!(r.error(), "key_mismatch");
    assert_eq!(live_agents(&mut api, &tenant), 1);
    assert_eq!(restores(&mut api, &tenant), 2);
    let r = reach(&api, &token_d, &tenant);
    assert_eq!(
        (r.me, r.projects, r.ledger, r.git),
        (200, 200, 200, true),
        "{r:?}"
    );

    // Keys change only by rotation, and the rotated-in key restores: `sf agent restore` with it replaces `d`.
    let ccsd_f = Ccsd::start();
    let state_f = home.0.join("f").join("session.json");
    let (_, _, url_f) = pairing(&api);
    let out = sf_ok(
        &[
            "agent",
            "restore",
            &url_f,
            "--key",
            next_file.to_str().unwrap(),
            "--tenant",
            &tenant,
        ],
        &ccsd_f.socket,
        &state_f,
    );
    assert!(out.starts_with("restored: agent "), "{out}");
    let me_f = whoami(&ccsd_f.socket, &state_f);
    assert_eq!(me_f["tenant_id"].as_str().unwrap(), tenant);
    assert_ne!(
        me_f["recovery_key_fingerprint"].as_str().unwrap(),
        org.owner_fingerprint,
        "the rotated-in key is the tenant's one active key"
    );
    assert_superseded(&api, &token_d, &tenant, "the second replacement");
    // The rotated-away key gets no new approval.
    let r = approval(
        &api,
        "restore",
        &tenant,
        &org.owner_public,
        &public_of(&new_key()),
    );
    assert_eq!(r.status, 401, "{}", r.body);
    assert_eq!(r.error(), "key_mismatch");
    assert_eq!(live_agents(&mut api, &tenant), 1);
    assert_eq!(restores(&mut api, &tenant), 3);
    let keys = count(
        &mut api,
        "select count(*)::text from tenant_recovery_keys where tenant_id = $1::uuid and status = 'active'",
        &tenant,
    );
    assert_eq!(
        keys, 1,
        "a restoration leaves exactly one active recovery key"
    );

    // The audit log names each restoration by the owner key's fingerprint, and the forged one as denied. It holds
    // no private key.
    let rows = api
        .db
        .query(
            "select actor_id, result, coalesce(detail::text, '') from audit_log
             where action = 'organization.restore' and resource_id = $1 order by id",
            &[Some(&tenant)],
        )
        .unwrap()
        .rows;
    let allowed: Vec<_> = rows
        .iter()
        .filter(|r| r[1].as_deref() == Some("allowed"))
        .collect();
    assert_eq!(allowed.len(), 3, "{rows:?}");
    for row in &allowed[..2] {
        assert_eq!(row[0].as_deref(), Some(org.owner_fingerprint.as_str()));
    }
    for row in &allowed {
        assert!(row[2].as_deref().unwrap().contains("retired_agents"));
    }
    assert!(
        rows.iter().any(|r| r[1].as_deref() == Some("denied")),
        "{rows:?}"
    );
    let pem = std::fs::read_to_string(&org.owner_file).unwrap();
    for row in &rows {
        for cell in row.iter().flatten() {
            assert!(!cell.contains(pem.lines().nth(1).unwrap()));
        }
    }
}

#[test]
fn losing_every_agent_key_and_the_recovery_key_is_unrecoverable() {
    let pg = melt_runtime::testpg::start();
    let mut api = start_api(&pg, "key_loss_unrecoverable");
    let home = Dir::new("unrecoverable");
    let (mut ccsd_a, mut ccsd_b, ccsd_c) = (Ccsd::start(), Ccsd::start(), Ccsd::start());
    let org = found_org(&mut api, &home, &[&ccsd_a, &ccsd_b]);
    let tenant = org.tenant.clone();

    // Every agent key and the recovery key are lost.
    ccsd_a.restart();
    ccsd_b.restart();
    std::fs::remove_file(&org.owner_file).unwrap();
    drop(org.owner);

    // Whoever asks with any other key gets nothing: `sf agent restore`, a provisioning, or a raw approval.
    let guess_file = home.0.join("guess.key");
    let state_c = home.0.join("c").join("session.json");
    let (guess_public, guess) = generate_recovery_key(&guess_file, &ccsd_c.socket, &state_c);
    let (_, _, url) = pairing(&api);
    let err = sf_err(
        &[
            "agent",
            "restore",
            &url,
            "--key",
            guess_file.to_str().unwrap(),
            "--tenant",
            &tenant,
        ],
        &ccsd_c.socket,
        &state_c,
    );
    assert!(err.contains("key_mismatch"), "{err}");
    let r = call(
        &api,
        "POST",
        "/v1/recovery-keys/challenges",
        None,
        Some(&json!({ "tenant_id": tenant, "action": "provision", "public_key": guess_public })),
    );
    // `provision` is no action: it is an unknown action like any other.
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(r.error(), "unknown_action");
    let replacement = new_key();
    let r = approval(
        &api,
        "restore",
        &tenant,
        &guess_public,
        &public_of(&replacement),
    );
    assert_eq!(r.status, 401, "{}", r.body);
    // A guessed key's signature over an approval issued for the registered key is a bad proof.
    let a = approval(
        &api,
        "restore",
        &tenant,
        &org.owner_public,
        &public_of(&replacement),
    )
    .json();
    let (_, spare, _) = pairing(&api);
    let c = agent_challenge(
        &api,
        RESTORE_CHALLENGES,
        &tenant,
        &spare,
        &public_of(&replacement),
    )
    .json();
    let r = call(
        &api,
        "POST",
        RESTORES,
        Some(TOKEN),
        Some(&submission(&tenant, &a, &guess, &c, &replacement)),
    );
    assert_eq!(r.status, 401, "{}", r.body);
    // The browsers of the lost agents recover nothing: browser recovery needs an enrolled agent's key.
    let (_, fresh, _) = pairing(&api);
    let r = call(
        &api,
        "POST",
        "/v1/recoveries/challenges",
        None,
        Some(&json!({ "public_key": public_of(&replacement), "pairing_address": fresh })),
    );
    // The challenge is issued as for any key, and its proof recovers nothing.
    assert_eq!(r.status, 201, "{}", r.body);
    let r = call(
        &api,
        "POST",
        "/v1/recoveries",
        None,
        Some(&agent_proof_as(&r.json(), &replacement, "challenge_id")),
    );
    assert_eq!(r.status, 401, "{}", r.body);

    // Nothing changed: the lost agents are still the tenant's, unusable, and no restoration was recorded.
    assert_eq!(live_agents(&mut api, &tenant), 3);
    assert_eq!(restores(&mut api, &tenant), 0);

    // Another organization's owner, with the recovery key its own first claim bound, restores nothing here.
    let (_, other_address, _) = pairing(&api);
    let other = common::recovery::claim(&api.origin, &other_address);
    let r = approval(
        &api,
        "restore",
        &tenant,
        &other.recovery.public(),
        &public_of(&replacement),
    );
    assert_eq!(r.status, 401, "{}", r.body);
    assert_eq!(r.error(), "key_mismatch");
    let mut foreign = submission(&tenant, &a, &other.recovery.0, &c, &replacement);
    foreign["owner_proof"]["public_key"] = json!(other.recovery.public());
    let r = call(&api, "POST", RESTORES, None, Some(&foreign));
    assert_eq!(r.status, 401, "{}", r.body);
    assert_eq!(live_agents(&mut api, &tenant), 3);
    assert_eq!(restores(&mut api, &tenant), 0);
}
