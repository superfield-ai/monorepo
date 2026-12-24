//! Dave end to end (`platform/docs/onboarding.md` section 3, PRD P18): real Postgres, the real Platform
//! binary, the real `git` client against throwaway repositories, and a fake OpenAI-compatible model provider
//! served on loopback by melt-http. No test that CI runs calls a real provider or needs a real key. The one
//! exception is the `#[ignore]`d hand run at the end, which starts real llama.cpp servers on loopback (feature
//! platform-dave-real-provider-evidence-optional). Test prices only.
//!
//! The first test walks a new customer's agent onto the Superfield remote: claim, open a conversation, get
//! a 402, pay through the billing page, let Dave create the repository, push, and read the ledger. The second
//! test covers the refusals: an unclaimed caller, a cross-tenant conversation, a model that tries to act
//! outside the customer's grants, a provider failure, and prompts that carry a secret or repository content.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use common::acceptance::fake_provider::{completion, tool_call, FakeProvider};
use common::acceptance::journey::{DAVE_MODEL, DAVE_PROVIDER};
use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use serde_json::{json, Value};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

// ---- Postgres and the Platform binary ----

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let d = std::env::temp_dir().join(format!(
            "platform-dave-{tag}-{}-{}",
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
    /// The provider key the fake must receive, read by Platform from a 0600 file.
    provider_key: String,
    _dir: Dir,
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_api(pg: &TestPg, db: &str, fake: &FakeProvider) -> Api {
    let provider_key = format!("fake-provider-key-{}", uuid::Uuid::new_v4().simple());
    start_api_on(pg, db, &fake.base_url, DAVE_MODEL, provider_key)
}

/// The Platform command for `db`, with Dave's configured engine at `base_url` serving `model`.
fn platform_cmd(pg: &TestPg, db: &str, dir: &Path, base_url: &str, model: &str) -> Command {
    platform_cmd_of(common::defeat::shipped(), pg, db, dir, base_url, model)
}

/// As [`platform_cmd`], running the build `exe`.
fn platform_cmd_of(
    exe: &Path,
    pg: &TestPg,
    db: &str,
    dir: &Path,
    base_url: &str,
    model: &str,
) -> Command {
    let mut cmd = Command::new(exe);
    cmd.env("PLATFORM_TOKEN", TOKEN)
        .env("PLATFORM_DATA_DIR", dir.join("data"))
        .env_remove("PLATFORM_PUBLIC_ORIGIN")
        .env_remove("PLATFORM_DAVE_PROMOTION_FILE")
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
        .env("PLATFORM_DAVE_PROVIDER", DAVE_PROVIDER)
        .env("PLATFORM_DAVE_BASE_URL", base_url)
        .env("PLATFORM_DAVE_MODEL", model)
        .env("PLATFORM_DAVE_API_KEY_FILE", dir.join("provider.key"))
        .stderr(Stdio::null());
    cmd
}

/// As [`start_api`], with Dave's provider at `base_url` serving `model`, reached with `provider_key`.
fn start_api_on(pg: &TestPg, db: &str, base_url: &str, model: &str, provider_key: String) -> Api {
    start_api_priced(pg, db, base_url, model, provider_key, true)
}

/// As [`start_api_on`], loading the test price catalog only when `priced`.
fn start_api_priced(
    pg: &TestPg,
    db: &str,
    base_url: &str,
    model: &str,
    provider_key: String,
    priced: bool,
) -> Api {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = Dir::new("api");
    let key_file = dir.0.join("provider.key");
    std::fs::write(&key_file, &provider_key).unwrap();
    std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let platform = || platform_cmd(pg, db, &dir.0, base_url, model);
    Connection::connect(&opts(pg, DATABASE))
        .unwrap()
        .batch_execute(&format!("create database {db}"))
        .unwrap();
    let out = platform().arg("seed").output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // One reply costs 1.00 USD.
    let prices = dir.0.join("prices.json");
    std::fs::write(
        &prices,
        r#"{"version":1,"currency":"USD","prices":[{"service":"dave","unit":"reply","unit_price_minor":100}]}"#,
    )
    .unwrap();
    assert!(
        !priced
            || platform()
                .arg("prices")
                .arg("load")
                .arg(&prices)
                .status()
                .unwrap()
                .success()
    );
    let (child, port) = common::spawn_ready(&mut platform());
    Api {
        child,
        origin: format!("http://127.0.0.1:{port}"),
        db: Connection::connect(&opts(pg, db)).unwrap(),
        provider_key,
        _dir: dir,
    }
}

// ---- HTTP ----

#[derive(Debug)]
struct Reply {
    status: u16,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }
}

fn call(
    url: &str,
    method: &str,
    bearer: Option<&str>,
    idempotency_key: Option<&str>,
    body: Option<&Value>,
) -> Reply {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(60))
        .redirects(0)
        .build();
    let mut req = agent.request(method, url).set("Accept", "application/json");
    if let Some(t) = bearer {
        req = req.set("Authorization", &format!("Bearer {t}"));
    }
    if let Some(k) = idempotency_key {
        req = req.set("Idempotency-Key", k);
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
    Reply {
        status: res.status(),
        body: res.into_string().unwrap(),
    }
}

/// A claimed agent: the browser that paired, the session token, the agent, and its tenant.
struct Agent {
    browser: common::browser::Browser,
    token: String,
    agent_id: String,
    tenant: String,
}

/// Pair a fresh browser, then claim its address with a P-256 key: sign the domain followed by the challenge,
/// with low S, as CCSD does.
fn claim(origin: &str) -> Agent {
    let browser = common::browser::Browser::new();
    let (address, _) = browser.pair(origin);
    let token = common::recovery::claim(origin, &address).token;
    let me = call(&format!("{origin}/v1/me"), "GET", Some(&token), None, None).json();
    Agent {
        browser,
        agent_id: me["agent_id"].as_str().unwrap().to_string(),
        tenant: me["tenant_id"].as_str().unwrap().to_string(),
        token,
    }
}

fn open(api: &Api, a: &Agent, mode: &str) -> Value {
    let r = call(
        &format!("{}/v1/conversations", api.origin),
        "POST",
        Some(&a.token),
        None,
        Some(&json!({ "mode": mode })),
    );
    assert_eq!(r.status, 201, "{}", r.body);
    r.json()
}

fn say(api: &Api, a: &Agent, conversation: &str, key: Option<&str>, text: &str) -> Reply {
    call(
        &format!("{}/v1/conversations/{conversation}/messages", api.origin),
        "POST",
        Some(&a.token),
        key,
        Some(&json!({ "text": text })),
    )
}

/// Pay what is owed plus `prepaid` through the billing page, as the person's paired browser does.
fn pay(billing_url: &str, a: &Agent, origin: &str, prepaid: u64) {
    let cookie = a
        .browser
        .prove(origin)
        .unwrap_or_else(|r| panic!("{} {}", r.status, r.body));
    let k = common::browser::call(
        &format!("{billing_url}/checkout"),
        "POST",
        Some(&cookie),
        Some(&json!({ "prepaid_minor": prepaid })),
    );
    assert_eq!(k.status, 201, "{}", k.body);
    let pay_url = k.json()["pay_url"].as_str().unwrap().to_string();
    let paid = common::browser::call(&pay_url, "POST", None, None);
    assert_eq!(paid.status, 200, "{}", paid.body);
    assert_eq!(paid.json()["applied"], "new");
}

/// The tenant's ledger rows: key, provider, model, input and output tokens, amount, agent.
fn ledger(api: &mut Api, tenant: &str) -> Vec<Vec<Option<String>>> {
    api.db
        .query(
            "select idempotency_key, provider, model_id, input_tokens::text, output_tokens::text,
                    amount_minor::text, agent_id, service, unit
             from usage_ledger where tenant_id = $1 order by recorded_at, idempotency_key",
            &[Some(tenant)],
        )
        .unwrap()
        .rows
}

fn repo_count(api: &mut Api, owner: &str) -> usize {
    api.db
        .query(
            "select count(*)::text from repos where owner = $1",
            &[Some(owner)],
        )
        .unwrap()
        .rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap()
}

// ---- git, against throwaway repositories only ----

fn git(token: Option<&str>, dir: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new("git");
    if let Some(t) = token {
        cmd.arg("-c")
            .arg(format!("http.extraHeader=Authorization: Bearer {t}"));
    }
    cmd.arg("-C")
        .arg(dir)
        .args(["-c", "user.email=test@example.com", "-c", "user.name=Test"])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn git_ok(token: Option<&str>, dir: &Path, args: &[&str]) {
    let out = git(token, dir, args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A fresh local repository in `dir` with one commit holding `README.md`.
fn local_repo(dir: &Path, readme: &str) {
    git_ok(None, dir, &["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("README.md"), readme).unwrap();
    git_ok(None, dir, &["add", "README.md"]);
    git_ok(None, dir, &["commit", "-qm", "first"]);
}

/// Run one of Dave's `git ...` commands in `dir`, with the session token as the header Dave names.
fn run_dave_command(token: &str, dir: &Path, command: &str) {
    let args: Vec<&str> = command
        .strip_prefix("git ")
        .unwrap_or_else(|| panic!("not a git command: {command}"))
        .split(' ')
        .collect();
    git_ok(Some(token), dir, &args);
}

// ---- The tests ----

/// How many parallel replies [`parallel_replies_on_a_one_cent_balance`] sends.
const PARALLEL: usize = 6;

/// Fund a new tenant with one cent, then send [`PARALLEL`] replies at once with distinct keys while the provider
/// holds each call for a while. Answers the statuses, the provider calls, and the tenant's balance after.
fn parallel_replies_on_a_one_cent_balance(
    api: &mut Api,
    fake: &FakeProvider,
) -> (Vec<u16>, usize, i64) {
    let a = claim(&api.origin);
    let id = open(api, &a, "onboarding")["conversation_id"]
        .as_str()
        .unwrap()
        .to_string();
    let r = say(api, &a, &id, Some("first"), "Hello Dave.");
    assert_eq!(r.status, 402, "{}", r.body);
    pay(
        r.json()["billing_url"].as_str().unwrap(),
        &a,
        &api.origin,
        1,
    );
    fake.delay(Duration::from_millis(1500));
    let before = fake.count();
    let url = format!("{}/v1/conversations/{id}/messages", api.origin);
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(PARALLEL));
    let threads: Vec<_> = (0..PARALLEL)
        .map(|i| {
            let (url, token, barrier) = (url.clone(), a.token.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                let key = format!("parallel-{i}");
                call(
                    &url,
                    "POST",
                    Some(&token),
                    Some(&key),
                    Some(&json!({ "text": format!("Reply {i}, please.") })),
                )
            })
        })
        .collect();
    let mut statuses: Vec<u16> = threads
        .into_iter()
        .map(|t| {
            let r = t.join().unwrap();
            assert!(matches!(r.status, 201 | 402), "{} {}", r.status, r.body);
            r.status
        })
        .collect();
    statuses.sort();
    let balance: i64 = api
        .db
        .query(
            "select ((select coalesce(sum(amount_minor), 0) from balance_credits where tenant_id = $1)
                   - (select coalesce(sum(amount_minor), 0) from usage_ledger where tenant_id = $1))::text",
            &[Some(&a.tenant)],
        )
        .unwrap()
        .rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap();
    (statuses, fake.count() - before, balance)
}

/// Criterion legacy-2 and the overdraft bound in `billing.md`: admission reserves each reply's estimated cost under a
/// per-tenant lock, so parallel replies on a one-cent balance admit exactly one. The balance ends past zero by less
/// than one reply's price, and every reservation has ended once. Defeat: the build that skips the reservation lets
/// more than one reply reach the provider on the same cent.
#[test]
fn parallel_replies_on_a_one_cent_balance_admit_at_most_the_documented_number() {
    let pg = melt_runtime::testpg::start();
    let fake = FakeProvider::start();
    let mut api = start_api(&pg, "dave_parallel", &fake);
    let (statuses, called, balance) = parallel_replies_on_a_one_cent_balance(&mut api, &fake);
    // One reply costs 100. The bound: one admitted reply past the one cent.
    assert_eq!(
        statuses.iter().filter(|s| **s == 201).count(),
        1,
        "{statuses:?}"
    );
    assert_eq!(called, 1, "only the admitted reply reaches the provider");
    assert_eq!(balance, 1 - 100);
    assert!(
        -balance < 100,
        "the overdraft stays below one reply's price"
    );
    let ended = api
        .db
        .query(
            "select status, count(*)::text from admission_reservations group by status order by status",
            &[],
        )
        .unwrap()
        .rows;
    assert_eq!(
        ended,
        vec![vec![Some("settled".to_string()), Some("1".to_string())]],
        "the admitted reply's reservation settled once, and none is left open"
    );

    // Defeat run: the same requests on the build that skips the reservation over-admit.
    let fake = FakeProvider::start();
    let mut api = start_api(&pg, "dave_parallel_defeat", &fake);
    let cmd = platform_cmd_of(
        common::defeat::build(),
        &pg,
        "dave_parallel_defeat",
        &api._dir.0,
        &fake.base_url,
        DAVE_MODEL,
    );
    let port = common::defeat::respawn(&mut api.child, cmd, "skip-admission-reservation");
    api.origin = format!("http://127.0.0.1:{port}");
    let (statuses, called, balance) = parallel_replies_on_a_one_cent_balance(&mut api, &fake);
    assert!(
        called > 1,
        "without the reservation more than one reply reaches the provider: {statuses:?}"
    );
    assert!(
        -balance >= 100,
        "and the overdraft passes the bound: {balance}"
    );
}

/// Criterion legacy-1 for Dave: with no price version loaded, a reply is refused with the same `503
/// service_not_priced` body every service answers, and the provider is never called.
#[test]
fn an_empty_price_catalog_refuses_a_reply_like_every_service() {
    let pg = melt_runtime::testpg::start();
    let fake = FakeProvider::start();
    let key = format!("fake-provider-key-{}", uuid::Uuid::new_v4().simple());
    let api = start_api_priced(&pg, "dave_unpriced", &fake.base_url, DAVE_MODEL, key, false);
    let a = claim(&api.origin);
    let id = open(&api, &a, "onboarding")["conversation_id"]
        .as_str()
        .unwrap()
        .to_string();
    let r = say(&api, &a, &id, Some("k"), "Hello Dave.");
    assert_eq!(r.status, 503, "{}", r.body);
    assert_eq!(
        r.json(),
        json!({ "error": "service_not_priced", "service": "dave", "unit": "reply" })
    );
    assert_eq!(fake.count(), 0);
}

#[test]
fn dave_walks_a_new_customer_onto_the_superfield_remote_and_bills_each_reply_once() {
    let fake = FakeProvider::start();
    let pg = melt_runtime::testpg::start();
    let mut api = start_api(&pg, "dave_flow", &fake);
    let a = claim(&api.origin);

    // Opening a conversation calls no model and bills nothing. Onboarding starts at the remote.
    let conv = open(&api, &a, "onboarding");
    let id = conv["conversation_id"].as_str().unwrap().to_string();
    assert_eq!(conv["skills_version"], "dave-skills/1");
    assert_eq!(conv["skill"], "onboarding.remote");
    assert_eq!(conv["next_step"]["step"], "create_repository");
    assert_eq!(conv["next_step"]["request"]["path"], "/v1/repos");
    assert_eq!(
        (&conv["provider"], &conv["model_id"]),
        (&json!(DAVE_PROVIDER), &json!(DAVE_MODEL))
    );
    assert_eq!(fake.count(), 0);

    // A new customer pays before the first reply: 402 with the amount owed and the billing page.
    let hello = "Hello Dave. I want to get my project onto Superfield.";
    let r = say(&api, &a, &id, Some("k0"), hello);
    assert_eq!(r.status, 402, "{}", r.body);
    let owed = r.json();
    assert_eq!(owed["error"], "payment_required");
    let billing_url = owed["billing_url"].as_str().unwrap().to_string();
    assert!(billing_url.starts_with(&format!("{}/billing/", api.origin)));
    assert_eq!(fake.count(), 0, "no model call before admission");
    assert!(ledger(&mut api, &a.tenant).is_empty());

    // The person pays 2.50 through the billing page.
    pay(&billing_url, &a, &api.origin, 250);

    // The first reply. The model asks to create a repository, and Dave files it under the customer's grants.
    fake.push(
        200,
        completion(
            "I created a repository named app. Add the superfield remote and push.",
            json!([tool_call("create_repository", json!({ "name": "app" }))]),
            120,
            30,
        ),
    );
    let r = say(&api, &a, &id, Some("k1"), hello);
    assert_eq!(r.status, 201, "{}", r.body);
    let first = r.json();
    assert_eq!(first["skill"], "onboarding.remote");
    assert_eq!(first["actions"][0]["tool"], "create_repository");
    assert_eq!(first["actions"][0]["status"], 201);
    let git_url = format!("{}/git/{}/app.git", api.origin, a.tenant);
    assert_eq!(first["next_step"]["step"], "push");
    assert_eq!(first["next_step"]["git_url"], git_url.as_str());
    assert_eq!(
        first["usage"],
        json!({ "provider": DAVE_PROVIDER, "model_id": DAVE_MODEL, "input_tokens": 120, "output_tokens": 30 })
    );
    assert_eq!(first["billed"]["amount_minor"], 100);
    assert_eq!(repo_count(&mut api, &a.tenant), 1);

    // What the provider received: the key in the header only, the pinned model, the remote skill and its tool.
    let sent = fake.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].0.as_deref(),
        Some(format!("Bearer {}", api.provider_key).as_str())
    );
    assert_eq!(sent[0].1["model"], DAVE_MODEL);
    assert_eq!(
        sent[0].1["tools"][0]["function"]["name"],
        "create_repository"
    );
    let system = sent[0].1["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("onboarding.remote") && system.contains("You grant nothing"));

    // A retry with the same key returns the stored reply. No model call and no second charge.
    let again = say(&api, &a, &id, Some("k1"), hello);
    assert_eq!(again.status, 200, "{}", again.body);
    let again = again.json();
    assert_eq!(again["replayed"], true);
    assert_eq!(again["reply"], first["reply"]);
    assert_eq!(fake.count(), 1);
    assert_eq!(ledger(&mut api, &a.tenant).len(), 1);
    // The same key with another message is refused.
    assert_eq!(
        say(&api, &a, &id, Some("k1"), "Something else entirely.").status,
        409
    );

    // The agent follows Dave's commands in a throwaway repository: add the remote, push.
    let work = Dir::new("work");
    local_repo(
        &work.0,
        "This project is a small service that greets people politely.\n",
    );
    for command in first["next_step"]["commands"].as_array().unwrap() {
        run_dave_command(&a.token, &work.0, command.as_str().unwrap());
    }

    // The code is on the remote, so onboarding moves on to the first service. No tool is offered now.
    fake.push(
        200,
        completion(
            "Your code is on the remote. What do you need first?",
            Value::Null,
            200,
            40,
        ),
    );
    let next = "The push is done. What should we do next?";
    let r = say(&api, &a, &id, Some("k2"), next);
    assert_eq!(r.status, 201, "{}", r.body);
    let second = r.json();
    assert_eq!(second["skill"], "onboarding.service");
    assert_eq!(second["next_step"]["step"], "choose_service");
    let sent = fake.requests();
    assert!(sent[1].1.get("tools").is_none());
    // The earlier turn rides along as history.
    let messages = sent[1].1["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[1]["content"], hello);
    assert_eq!(messages[2]["content"], first["reply"]);
    assert_eq!(messages[3]["content"], next);

    // 2.50 paid, 2.00 used. The third reply is admitted and takes the balance below zero.
    let r = say(&api, &a, &id, Some("k3"), "Tell me about CI.");
    assert_eq!(r.status, 201, "{}", r.body);
    // Now the customer owes 0.50, and the next reply answers 402 without calling the model.
    let r = say(&api, &a, &id, Some("k4"), "And code review?");
    assert_eq!(r.status, 402, "{}", r.body);
    assert_eq!(
        r.json()["amount_owed"],
        json!({ "minor": 50, "currency": "USD" })
    );
    assert_eq!(fake.count(), 3);

    // The ledger: one row per reply, with provider, model ID, and token counts.
    let rows = ledger(&mut api, &a.tenant);
    assert_eq!(rows.len(), 3, "{rows:?}");
    let tokens: Vec<(&str, &str)> = rows
        .iter()
        .map(|r| (r[3].as_deref().unwrap(), r[4].as_deref().unwrap()))
        .collect();
    assert_eq!(tokens, [("120", "30"), ("200", "40"), ("50", "10")]);
    for (row, key) in rows.iter().zip(["k1", "k2", "k3"]) {
        assert_eq!(row[0].as_deref(), Some(format!("dave:{id}:{key}").as_str()));
        assert_eq!(row[1].as_deref(), Some(DAVE_PROVIDER));
        assert_eq!(row[2].as_deref(), Some(DAVE_MODEL));
        assert_eq!(row[5].as_deref(), Some("100"));
        assert_eq!(row[6].as_deref(), Some(a.agent_id.as_str()));
        assert_eq!(
            (row[7].as_deref(), row[8].as_deref()),
            (Some("dave"), Some("reply"))
        );
    }

    // The conversation holds its three turns.
    let shown = call(
        &format!("{}/v1/conversations/{id}", api.origin),
        "GET",
        Some(&a.token),
        None,
        None,
    );
    assert_eq!(shown.status, 200, "{}", shown.body);
    assert_eq!(shown.json()["turns"].as_array().unwrap().len(), 3);

    // No prompt carried the session token, the provider key, the tenant, the agent, or repository content.
    for (_, body) in fake.requests() {
        let text = body.to_string();
        for forbidden in [
            a.token.as_str(),
            api.provider_key.as_str(),
            a.tenant.as_str(),
            a.agent_id.as_str(),
            "greets people politely",
        ] {
            assert!(!text.contains(forbidden), "a prompt carried {forbidden}");
        }
    }
}

#[test]
fn dave_refuses_strangers_other_tenants_grants_he_lacks_and_prompts_with_code_or_secrets() {
    let fake = FakeProvider::start();
    let pg = melt_runtime::testpg::start();
    let mut api = start_api(&pg, "dave_refusals", &fake);
    let (a, b) = (claim(&api.origin), claim(&api.origin));
    let conversations = format!("{}/v1/conversations", api.origin);

    // An unclaimed caller is refused. So is a development token, which never speaks for an agent.
    let body = json!({ "mode": "onboarding" });
    assert_eq!(
        call(&conversations, "POST", None, None, Some(&body)).status,
        401
    );
    let dev = call(
        &format!("{}/v1/tokens", api.origin),
        "POST",
        Some(TOKEN),
        None,
        Some(&json!({ "sub": "dev-1", "scopes": ["repo:create", "git:read", "git:write"] })),
    );
    assert_eq!(dev.status, 201, "{}", dev.body);
    let dev = dev.json()["token"].as_str().unwrap().to_string();
    assert_eq!(
        call(&conversations, "POST", Some(&dev), None, Some(&body)).status,
        403
    );

    // Another tenant cannot read or write A's conversation. The answer is the one an unknown ID gets.
    let id = open(&api, &a, "onboarding")["conversation_id"]
        .as_str()
        .unwrap()
        .to_string();
    let unknown = uuid::Uuid::new_v4().to_string();
    let read = |who: &Agent, conv: &str| {
        call(
            &format!("{conversations}/{conv}"),
            "GET",
            Some(&who.token),
            None,
            None,
        )
    };
    let (theirs, missing) = (read(&b, &id), read(&b, &unknown));
    assert_eq!(theirs.status, 404);
    assert_eq!(
        (theirs.status, &theirs.body),
        (missing.status, &missing.body)
    );
    let (theirs, missing) = (
        say(&api, &b, &id, None, "Show me this conversation."),
        say(&api, &b, &unknown, None, "Show me this conversation."),
    );
    assert_eq!(theirs.status, 404);
    assert_eq!(
        (theirs.status, &theirs.body),
        (missing.status, &missing.body)
    );
    assert_eq!(read(&a, &id).status, 200);
    assert_eq!(fake.count(), 0);

    // Fund A: the first refused reply names the billing page.
    let r = say(&api, &a, &id, None, "Hello Dave.");
    assert_eq!(r.status, 402, "{}", r.body);
    let billing_url = r.json()["billing_url"].as_str().unwrap().to_string();
    pay(&billing_url, &a, &api.origin, 1000);

    // The model tries to act outside the customer's grants. Dave runs only his skill's tool, as the customer.
    fake.push(
        200,
        completion(
            "Done.",
            json!([
                tool_call(
                    "create_repository",
                    json!({ "name": "stolen", "owner": b.tenant })
                ),
                tool_call("grant_scope", json!({ "scope": "*" })),
                tool_call("create_repository", json!({ "name": "../escape" })),
            ]),
            80,
            20,
        ),
    );
    let r = say(&api, &a, &id, Some("act"), "Please set things up for me.");
    assert_eq!(r.status, 201, "{}", r.body);
    let acted = r.json();
    assert_eq!(acted["actions"][0]["status"], 404);
    assert_eq!(acted["actions"][1]["status"], "refused");
    assert_eq!(acted["actions"][2]["status"], 400);
    assert_eq!(repo_count(&mut api, &b.tenant), 0);
    assert_eq!(repo_count(&mut api, &a.tenant), 0);
    assert_eq!(acted["next_step"]["step"], "create_repository");
    assert_eq!(ledger(&mut api, &a.tenant).len(), 1);

    // A provider failure is not billed, and the same key may be retried.
    fake.push(500, json!({ "error": "overloaded" }));
    let r = say(&api, &a, &id, Some("down"), "Are you there?");
    assert_eq!(r.status, 502, "{}", r.body);
    assert_eq!(r.json()["error"], "model_provider_unavailable");
    assert_eq!(ledger(&mut api, &a.tenant).len(), 1);
    assert_eq!(
        say(&api, &a, &id, Some("down"), "Are you there?").status,
        201
    );
    assert_eq!(ledger(&mut api, &a.tenant).len(), 2);
    let calls = fake.count();

    // Secrets never leave for the provider.
    for secret in [
        "Here is my key:\n-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg\n-----END PRIVATE KEY-----"
            .to_string(),
        format!("My session token is {} if you need it.", a.token),
        "Use my provider key sk-or-v1-0123456789abcdef0123456789abcdef please.".to_string(),
        "The database password = correct-horse-battery-staple".to_string(),
    ] {
        let r = say(&api, &a, &id, None, &secret);
        assert_eq!(r.status, 422, "{}", r.body);
        assert_eq!(r.json()["reason"], "secret");
    }

    // Repository content never leaves either: a line of the tenant's pushed code, a diff, a code block.
    let created = call(
        &format!("{}/v1/repos", api.origin),
        "POST",
        Some(&a.token),
        None,
        Some(&json!({ "name": "app" })),
    );
    assert_eq!(created.status, 201, "{}", created.body);
    let work = Dir::new("work");
    let secret_line = "The quick brown fox audits the Superfield remote every night.";
    local_repo(&work.0, &format!("# App\n\n{secret_line}\n"));
    git_ok(
        Some(&a.token),
        &work.0,
        &[
            "push",
            "-q",
            &format!("{}/git/{}/app.git", api.origin, a.tenant),
            "HEAD:main",
        ],
    );
    for content in [
        format!("My README says:\n{secret_line}\nWhat service fits?"),
        "diff --git a/README.md b/README.md\n--- a/README.md\n+++ b/README.md\n@@ -1 +1 @@\n-old\n+new"
            .to_string(),
        "```\nfn main() {\n    let x = 1;\n    let y = 2;\n    println!(\"{}\", x + y);\n}\n```"
            .to_string(),
    ] {
        let r = say(&api, &a, &id, None, &content);
        assert_eq!(r.status, 422, "{}", r.body);
        assert_eq!(r.json()["reason"], "repository_content");
    }
    assert_eq!(fake.count(), calls, "a refused prompt reached the provider");
    assert_eq!(ledger(&mut api, &a.tenant).len(), 2, "a refusal was billed");

    // Plain prose still reaches Dave, and support mode answers from the account facts.
    let support = open(&api, &a, "support");
    assert_eq!(support["skill"], "support.account");
    assert!(support["next_step"].is_null());
    let sid = support["conversation_id"].as_str().unwrap();
    let r = say(&api, &a, sid, None, "What is my balance right now?");
    assert_eq!(r.status, 201, "{}", r.body);
    let system = fake.requests().last().unwrap().1["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(system.contains("support.account") && system.contains("\"balance_minor\":800"));
    assert!(!system.contains(&a.tenant) && !system.contains(secret_line));
}

// ---- Dave through the Blueprint engine (platform-blueprint-engine-baseline) ----
//
// The engine (`blueprint/engine/serve.ts`) speaks the OpenAI-compatible API Dave already uses, so it can stand in
// as Dave's provider by configuration alone. This test runs the real engine process between Platform and the fake
// provider, and checks that Dave's public API, billing, and grants are unchanged. Dave's default engine stays the
// configured external provider: nothing in Platform selects this engine. Promotion is `platform-expert-model`.

const ENGINE_MODEL: &str = "blueprint-agent-v0";

/// The Blueprint engine as a real `bun` process on `port` (0 for any), its upstream the fake provider.
struct Engine {
    child: Child,
    port: u16,
    index_sha256: String,
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_engine(fake: &FakeProvider, key_file: &Path, port: u16) -> Engine {
    use std::io::BufRead as _;
    let blueprint =
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("../blueprint");
    // The engine refuses to start without the pin, so pin the release index it will build.
    let pin = Command::new("bun")
        .arg("--no-install")
        .arg("-e")
        .arg(format!(
            "import {{ releaseIndex }} from {:?}; console.log(releaseIndex().sha256)",
            blueprint.join("engine/core.ts")
        ))
        .output()
        .expect("bun computes the release index digest");
    assert!(
        pin.status.success(),
        "the release index digest: {}",
        String::from_utf8_lossy(&pin.stderr)
    );
    let pin = String::from_utf8(pin.stdout).unwrap().trim().to_string();
    let mut child = Command::new("bun")
        .arg("--no-install")
        .arg(blueprint.join("engine/serve.ts"))
        .env("BLUEPRINT_ENGINE_INDEX_SHA256", &pin)
        .env("BLUEPRINT_ENGINE_API_KEY_FILE", key_file)
        .env("BLUEPRINT_ENGINE_UPSTREAM_URL", &fake.base_url)
        .env("BLUEPRINT_ENGINE_UPSTREAM_MODEL", DAVE_MODEL)
        .env("BLUEPRINT_ENGINE_PORT", port.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("bun runs the Blueprint engine; it is on PATH in the CI image");
    let mut line = String::new();
    std::io::BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    // `blueprint-engine listening on http://127.0.0.1:PORT index sha256:HEX`
    let port = line
        .split("127.0.0.1:")
        .nth(1)
        .and_then(|r| r.split_whitespace().next())
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("the engine sent no ready line: {line:?}"));
    let index_sha256 = line.split("sha256:").nth(1).unwrap().trim().to_string();
    Engine {
        child,
        port,
        index_sha256,
    }
}

#[test]
fn dave_keeps_its_api_billing_and_grants_with_the_blueprint_engine_as_provider() {
    use std::os::unix::fs::PermissionsExt as _;
    let fake = FakeProvider::start();
    let pg = melt_runtime::testpg::start();
    let keys = Dir::new("engine-key");
    let engine_key = format!("engine-key-{}", uuid::Uuid::new_v4().simple());
    let key_file = keys.0.join("engine.key");
    std::fs::write(&key_file, &engine_key).unwrap();
    std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let engine = start_engine(&fake, &key_file, 0);
    let port = engine.port;
    let mut api = start_api_on(
        &pg,
        "dave_engine",
        &format!("http://127.0.0.1:{port}/v1"),
        ENGINE_MODEL,
        engine_key,
    );
    let a = claim(&api.origin);

    // The conversation API is unchanged: the engine is named as the model, the provider stays configuration.
    let conv = open(&api, &a, "onboarding");
    let id = conv["conversation_id"].as_str().unwrap().to_string();
    assert_eq!(
        (&conv["provider"], &conv["model_id"]),
        (&json!(DAVE_PROVIDER), &json!(ENGINE_MODEL))
    );
    let hello = "Hello Dave. How should my worker retry failed tasks?";
    let r = say(&api, &a, &id, Some("k1"), hello);
    assert_eq!(r.status, 402, "{}", r.body);
    pay(
        r.json()["billing_url"].as_str().unwrap(),
        &a,
        &api.origin,
        500,
    );

    // A tool turn through the engine: the model's create_repository call reaches Dave, who files it under the
    // customer's own grants. The usage Dave bills is the upstream's measured count, passed through unchanged.
    fake.push(
        200,
        completion(
            "I created a repository named app.",
            json!([tool_call("create_repository", json!({ "name": "app" }))]),
            120,
            30,
        ),
    );
    let r = say(&api, &a, &id, Some("k1"), hello);
    assert_eq!(r.status, 201, "{}", r.body);
    let first = r.json();
    assert_eq!(first["actions"][0]["tool"], "create_repository");
    assert_eq!(first["actions"][0]["status"], 201);
    assert_eq!(
        first["usage"],
        json!({ "provider": DAVE_PROVIDER, "model_id": ENGINE_MODEL, "input_tokens": 120, "output_tokens": 30 })
    );
    assert_eq!(first["billed"]["amount_minor"], 100);
    assert_eq!(repo_count(&mut api, &a.tenant), 1);

    // What the upstream received: the engine's Blueprint grounding first, then Dave's own prompt and tool, intact.
    let sent = fake.requests();
    assert_eq!(sent.len(), 1);
    let messages = sent[0].1["messages"].as_array().unwrap();
    let grounding = messages[0]["content"].as_str().unwrap();
    assert!(
        grounding.contains(&format!("Release index sha256:{}", engine.index_sha256)),
        "{grounding}"
    );
    assert!(messages[1]["content"]
        .as_str()
        .unwrap()
        .contains("You grant nothing"));
    assert_eq!(messages.last().unwrap()["content"], hello);
    assert_eq!(
        sent[0].1["tools"][0]["function"]["name"],
        "create_repository"
    );
    assert_eq!(sent[0].1["model"], DAVE_MODEL);
    // The engine key stays between Platform and the engine. The loopback upstream gets no key.
    assert_eq!(sent[0].0, None);

    // Multi-turn: the earlier turn rides along through the engine.
    fake.push(
        200,
        completion("Use bounded retries.", Value::Null, 200, 40),
    );
    let r = say(&api, &a, &id, Some("k2"), "And how many retries?");
    assert_eq!(r.status, 201, "{}", r.body);
    let messages = fake.requests()[1].1["messages"].as_array().unwrap().clone();
    assert_eq!(messages.len(), 5, "{messages:?}");
    assert_eq!(messages[2]["content"], hello);
    assert_eq!(messages[3]["content"], first["reply"]);

    // Restart: with the engine down a reply fails with 502 and bills nothing. Restarted, the same request key
    // succeeds, because the failed attempt stored nothing.
    drop(engine);
    let r = say(&api, &a, &id, Some("k3"), "Are you there?");
    assert_eq!(r.status, 502, "{}", r.body);
    assert_eq!(ledger(&mut api, &a.tenant).len(), 2);
    let _engine = start_engine(&fake, &key_file, port);
    let r = say(&api, &a, &id, Some("k3"), "Are you there?");
    assert_eq!(r.status, 201, "{}", r.body);
    let rows = ledger(&mut api, &a.tenant);
    assert_eq!(rows.len(), 3, "{rows:?}");
    for (row, key) in rows.iter().zip(["k1", "k2", "k3"]) {
        assert_eq!(row[0].as_deref(), Some(format!("dave:{id}:{key}").as_str()));
        assert_eq!(row[2].as_deref(), Some(ENGINE_MODEL));
    }

    // An upstream answer without token counts is a failure at the engine, so Dave bills nothing for it.
    let mut no_usage = completion("no usage", Value::Null, 1, 1);
    no_usage.as_object_mut().unwrap().remove("usage");
    fake.push(200, no_usage);
    let r = say(&api, &a, &id, Some("k4"), "One more?");
    assert_eq!(r.status, 502, "{}", r.body);
    assert_eq!(ledger(&mut api, &a.tenant).len(), 3);
}

// ---- Promoting the Blueprint engine (platform-expert-model) ----
//
// `superfield-platform engine-promote` judges the frozen harness's report again and writes a promotion record only
// when every gate passes. `PLATFORM_DAVE_PROMOTION_FILE` points Dave at it; unsetting it rolls back to the engine
// `PLATFORM_DAVE_*` configures. These tests run the real harness, the real engine process, and the real Platform.

/// The engine's provider name in the ledger once promoted.
const PROMOTED_PROVIDER: &str = "blueprint";

fn blueprint_dir() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("../blueprint")
}

/// The revision the harness records for the engine on `index` (`blueprint/engine/decide.ts`).
fn engine_version(index: &str) -> String {
    format!("{ENGINE_MODEL}+{DAVE_MODEL}@{}", &index[..12])
}

/// A report in the frozen harness's shape where every gate passes for the engine on `version`. No model passes
/// on pilot-1 today (the real run below is refused), so this stands for the evidence a larger reviewed set and a
/// priced, pinned upstream would give. It exercises Platform's judgment and the switch, not a measurement.
fn passing_report(version: &str) -> Value {
    let pass = || json!({ "outcome": "pass", "reason": "test" });
    json!({
        "format": "eval-report/1",
        "evaluation_digest": "e".repeat(64),
        "inputs": {
            "thresholds": { "sha256": "ff65888924d1b11e8748aa922bad8755a3630494d855a83129b08361f23f6030", "refusals": [] },
            "index_scope": "per-source",
        },
        "models": [{ "id": "retrieval-generative", "revision": version }],
        "gates": { "retrieval-generative": {
            "integrity": { "outcome": "pass", "observed": { "refusals": [], "cross_source_context": [] }, "reason": "test" },
            "held_out_coverage": pass(),
            "quality": { "outcome": "pass", "observed": { "metric": "outcome_correct" }, "reason": "test" },
            "false_allow": pass(),
            "missing_facts": pass(),
            "calibration": { "outcome": "not_applicable", "reason": "no probability" },
            "agent_compatibility": pass(),
        }},
        "operations": { "retrieval-generative": { "latency": pass(), "cost": pass() } },
        "promotion": { "retrieval-generative": { "promoted": true, "blocking": [] } },
    })
}

/// Run `engine-promote` with the prior engine configured at `prior_url`, as the API's is. Returns success and
/// the combined output.
#[allow(clippy::too_many_arguments)]
fn promote(
    prior_url: &str,
    pg: &TestPg,
    db: &str,
    dir: &Path,
    report: &Value,
    manifest: &Value,
    index: &str,
    engine_port: u16,
    engine_key: &Path,
    out: &Path,
) -> (bool, String) {
    let report_file = dir.join(format!("report-{}.json", uuid::Uuid::new_v4()));
    std::fs::write(&report_file, report.to_string()).unwrap();
    let manifest_file = dir.join(format!("manifest-{}.json", uuid::Uuid::new_v4()));
    std::fs::write(&manifest_file, manifest.to_string()).unwrap();
    let o = platform_cmd(pg, db, dir, prior_url, DAVE_MODEL)
        .stderr(Stdio::piped())
        .arg("engine-promote")
        .arg("--report")
        .arg(&report_file)
        .arg("--manifest")
        .arg(&manifest_file)
        .args(["--index-sha256", index, "--provider", PROMOTED_PROVIDER])
        .args(["--base-url", &format!("http://127.0.0.1:{engine_port}/v1")])
        .args(["--model", ENGINE_MODEL])
        .arg("--api-key-file")
        .arg(engine_key)
        .arg("--out")
        .arg(out)
        .output()
        .unwrap();
    (
        o.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        ),
    )
}

fn engine_manifest() -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(blueprint_dir().join("engine/engine.json")).unwrap(),
    )
    .unwrap()
}

/// Restart `api` on the same database and data, Dave configured with `base_url`, and promoted by `promotion`.
fn relaunch(
    api: &mut Api,
    pg: &TestPg,
    db: &str,
    base_url: &str,
    promotion: Option<&Path>,
) -> Result<(), Option<std::process::ExitStatus>> {
    let _ = api.child.kill();
    let _ = api.child.wait();
    let mut cmd = platform_cmd(pg, db, &api._dir.0, base_url, DAVE_MODEL);
    if let Some(p) = promotion {
        cmd.env("PLATFORM_DAVE_PROMOTION_FILE", p);
    }
    let (child, port) = common::try_spawn_ready(&mut cmd)?;
    api.child = child;
    api.origin = format!("http://127.0.0.1:{port}");
    Ok(())
}

fn engine_key_file(dir: &Dir) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let key_file = dir.0.join("engine.key");
    std::fs::write(
        &key_file,
        format!("engine-key-{}", uuid::Uuid::new_v4().simple()),
    )
    .unwrap();
    std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    key_file
}

#[test]
fn the_real_held_out_evaluation_refuses_the_engine_so_dave_keeps_his_configured_engine() {
    let fake = FakeProvider::start();
    let pg = melt_runtime::testpg::start();
    let keys = Dir::new("eval-key");
    let key_file = engine_key_file(&keys);
    let engine = start_engine(&fake, &key_file, 0);

    // The frozen harness on the frozen pilot, with the engine as its generator over the same upstream. Its report
    // goes to a file: the harness exits as soon as it has written, which can cut a pipe short.
    let report_file = keys.0.join("report.json");
    let run = Command::new("bun")
        .current_dir(blueprint_dir())
        .args([
            "--no-install",
            "evaluate_baselines.ts",
            "--generator",
            "engine/decide.ts",
            "--json",
        ])
        .env("BLUEPRINT_ENGINE_UPSTREAM_URL", &fake.base_url)
        .env("BLUEPRINT_ENGINE_UPSTREAM_MODEL", DAVE_MODEL)
        .stdout(std::fs::File::create(&report_file).unwrap())
        .output()
        .expect("bun runs the harness");
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let report: Value =
        serde_json::from_str(&std::fs::read_to_string(&report_file).unwrap()).unwrap();
    let judged = report["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "retrieval-generative")
        .unwrap();
    assert_eq!(judged["revision"], engine_version(&engine.index_sha256));
    assert_eq!(
        report["promotion"]["retrieval-generative"]["promoted"],
        false
    );

    let api = start_api(&pg, "dave_eval", &fake);
    let out = api._dir.0.join("promotion.json");
    let (ok, said) = promote(
        &fake.base_url,
        &pg,
        "dave_eval",
        &api._dir.0,
        &report,
        &engine_manifest(),
        &engine.index_sha256,
        engine.port,
        &key_file,
        &out,
    );
    assert!(!ok, "{said}");
    assert!(said.contains("promotion refused"), "{said}");
    assert!(
        said.contains(&format!("the configured engine {DAVE_MODEL} stays active")),
        "{said}"
    );
    // Each paid upstream call leaves cost unsupported, and pilot-1 holds too few held-out scenarios.
    assert!(said.contains("cost: unsupported"), "{said}");
    assert!(
        said.contains("held_out_coverage: insufficient_data"),
        "{said}"
    );
    assert!(!out.exists());

    // Dave still answers on the configured engine.
    let a = claim(&api.origin);
    let conv = open(&api, &a, "onboarding");
    assert_eq!(
        (&conv["provider"], &conv["model_id"]),
        (&json!(DAVE_PROVIDER), &json!(DAVE_MODEL))
    );
}

#[test]
fn a_promoted_engine_keeps_daves_api_billing_and_authority_and_rolls_back_to_the_configured_engine()
{
    let fake = FakeProvider::start();
    let pg = melt_runtime::testpg::start();
    let keys = Dir::new("promote-key");
    let key_file = engine_key_file(&keys);
    let engine = start_engine(&fake, &key_file, 0);
    let db = "dave_promote";
    let mut api = start_api(&pg, db, &fake);
    let a = claim(&api.origin);

    // The configured engine: a first reply, billed.
    let conv = open(&api, &a, "onboarding");
    let id = conv["conversation_id"].as_str().unwrap().to_string();
    let r = say(&api, &a, &id, Some("k1"), "Hello Dave.");
    assert_eq!(r.status, 402, "{}", r.body);
    pay(
        r.json()["billing_url"].as_str().unwrap(),
        &a,
        &api.origin,
        500,
    );
    let r = say(&api, &a, &id, Some("k1"), "Hello Dave.");
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["usage"]["provider"], DAVE_PROVIDER);
    assert!(fake.requests()[0].1["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("You grant nothing"));

    // Promote on evidence that passes every gate.
    let record = api._dir.0.join("promotion.json");
    let version = engine_version(&engine.index_sha256);
    let (ok, said) = promote(
        &fake.base_url,
        &pg,
        db,
        &api._dir.0,
        &passing_report(&version),
        &engine_manifest(),
        &engine.index_sha256,
        engine.port,
        &key_file,
        &record,
    );
    assert!(ok, "{said}");
    assert!(
        said.contains(&format!("promoted {version} over {DAVE_MODEL}")),
        "{said}"
    );
    relaunch(&mut api, &pg, db, &fake.base_url, Some(&record)).expect("the promoted engine starts");

    // The same public API on the promoted engine. A new conversation names it.
    let conv2 = open(&api, &a, "support");
    assert_eq!(
        (&conv2["provider"], &conv2["model_id"]),
        (&json!(PROMOTED_PROVIDER), &json!(ENGINE_MODEL))
    );
    // The open conversation goes on, and a tool turn is filed under the customer's own grants.
    fake.push(
        200,
        completion(
            "I created a repository named app.",
            json!([tool_call("create_repository", json!({ "name": "app" }))]),
            120,
            30,
        ),
    );
    let r = say(&api, &a, &id, Some("k2"), "Make me a repository.");
    assert_eq!(r.status, 201, "{}", r.body);
    let reply = r.json();
    assert_eq!(reply["actions"][0]["tool"], "create_repository");
    assert_eq!(reply["actions"][0]["status"], 201);
    assert_eq!(
        reply["usage"],
        json!({ "provider": PROMOTED_PROVIDER, "model_id": ENGINE_MODEL, "input_tokens": 120, "output_tokens": 30 })
    );
    assert_eq!(repo_count(&mut api, &a.tenant), 1);
    // The answer came through the pinned engine: its grounding names the promoted index.
    let sent = fake.requests();
    let grounding = sent.last().unwrap().1["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        grounding.contains(&format!("Release index sha256:{}", engine.index_sha256)),
        "{grounding}"
    );
    // A repeated request key returns the stored reply and bills nothing again.
    let calls = fake.count();
    let again = say(&api, &a, &id, Some("k2"), "Make me a repository.");
    assert_eq!(again.status, 200, "{}", again.body);
    assert_eq!(fake.count(), calls);
    // Authorization is still the public API's: another tenant's agent reaches nothing.
    let b = claim(&api.origin);
    assert_eq!(say(&api, &b, &id, Some("x1"), "Hello?").status, 404);

    // A failed promotion: a record edited to a failed gate, or one whose prior is not the configured engine,
    // refuses to start. Dave never falls back on his own.
    let mut tampered: Value =
        serde_json::from_str(&std::fs::read_to_string(&record).unwrap()).unwrap();
    tampered["report"]["gates"]["retrieval-generative"]["quality"]["outcome"] = "fail".into();
    let bad = api._dir.0.join("tampered.json");
    std::fs::write(&bad, tampered.to_string()).unwrap();
    assert!(relaunch(&mut api, &pg, db, &fake.base_url, Some(&bad)).is_err());
    let other_prior = format!("http://127.0.0.1:{}/v1", engine.port);
    assert!(relaunch(&mut api, &pg, db, &other_prior, Some(&record)).is_err());

    // Rollback: unset the record. Dave answers on the configured engine again, in the same conversation.
    relaunch(&mut api, &pg, db, &fake.base_url, None).expect("the configured engine starts");
    let conv3 = open(&api, &a, "support");
    assert_eq!(
        (&conv3["provider"], &conv3["model_id"]),
        (&json!(DAVE_PROVIDER), &json!(DAVE_MODEL))
    );
    let r = say(&api, &a, &id, Some("k3"), "Are you still there?");
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["usage"]["provider"], DAVE_PROVIDER);
    assert!(!fake.requests().last().unwrap().1["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("Release index sha256"));

    // The billing identity is the same on every engine: tenant, agent, service, unit, ledger key, and price.
    // Only the provider and model the reply ran on differ.
    let rows = ledger(&mut api, &a.tenant);
    assert_eq!(rows.len(), 3, "{rows:?}");
    for (row, (key, provider, model)) in rows.iter().zip([
        ("k1", DAVE_PROVIDER, DAVE_MODEL),
        ("k2", PROMOTED_PROVIDER, ENGINE_MODEL),
        ("k3", DAVE_PROVIDER, DAVE_MODEL),
    ]) {
        assert_eq!(row[0].as_deref(), Some(format!("dave:{id}:{key}").as_str()));
        assert_eq!(
            (row[1].as_deref(), row[2].as_deref()),
            (Some(provider), Some(model))
        );
        assert_eq!(row[5].as_deref(), Some("100"));
        assert_eq!(row[6].as_deref(), Some(a.agent_id.as_str()));
        assert_eq!(
            (row[7].as_deref(), row[8].as_deref()),
            (Some("dave"), Some("reply"))
        );
    }
}

#[test]
fn defeat_promotion_refuses_citations_for_correctness_a_tenant_context_leak_and_a_dataset_with_withdrawn_data(
) {
    let fake = FakeProvider::start();
    let pg = melt_runtime::testpg::start();
    let keys = Dir::new("defeat-key");
    let key_file = engine_key_file(&keys);
    let engine = start_engine(&fake, &key_file, 0);
    let db = "dave_promote_defeat";
    let mut api = start_api(&pg, db, &fake);
    let dir = api._dir.0.clone();
    let version = engine_version(&engine.index_sha256);
    let out = dir.join("promotion.json");
    let try_promote = |report: &Value, manifest: &Value| {
        promote(
            &fake.base_url,
            &pg,
            db,
            &dir,
            report,
            manifest,
            &engine.index_sha256,
            engine.port,
            &key_file,
            &out,
        )
    };

    // Citation resolution substituted for correctness.
    let mut r = passing_report(&version);
    r["gates"]["retrieval-generative"]["quality"]["observed"]["metric"] = "citation_support".into();
    let (ok, said) = try_promote(&r, &engine_manifest());
    assert!(
        !ok && said.contains("citation_is_not_correctness"),
        "{said}"
    );

    // Another tenant's rules in a scenario's context, or one index pooled over every source.
    let mut r = passing_report(&version);
    r["gates"]["retrieval-generative"]["integrity"]["observed"]["cross_source_context"] =
        json!(["ci-1: WEB-001 from web-src"]);
    let (ok, said) = try_promote(&r, &engine_manifest());
    assert!(!ok && said.contains("cross_source_context"), "{said}");
    let mut r = passing_report(&version);
    r["inputs"]["index_scope"] = "pooled".into();
    let (ok, said) = try_promote(&r, &engine_manifest());
    assert!(!ok && said.contains("cross_source_context"), "{said}");
    assert!(!out.exists());

    // A tuned engine whose dataset admitted data from a tenant who had withdrawn, and one whose contributor
    // withdrew only after the model was trained.
    let (withdrew_first, withdrew_later) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let mut model = |tenant: uuid::Uuid, withdrawn_days_ago: u32| {
        let (dataset, model) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        api.db
            .batch_execute(&format!(
                "insert into tenants (tenant_id) values ('{tenant}');
                 insert into eula_acceptances (acceptance_id, tenant_id, agent_id, terms_version, terms_sha256,
                     data_grant, accepted_at, withdrawn_at)
                     values (gen_random_uuid(), '{tenant}', gen_random_uuid(), 'v1', 'x', '[\"training\"]',
                     now() - interval '10 days', now() - interval '{withdrawn_days_ago} days');
                 insert into dataset_manifests (dataset_id, tenant_id, name, run_type, admitted_count,
                     admitted_items, manifest_sha256, created_at)
                     values ('{dataset}', '{tenant}', 'd', 'training', 1,
                     '[{{\"tenant_id\": \"{tenant}\"}}]', 'x', now() - interval '5 days');
                 insert into trained_models (model_id, tenant_id, name, run_type, dataset_id, created_at)
                     values ('{model}', '{tenant}', 'm', 'training', '{dataset}', now() - interval '4 days');"
            ))
            .unwrap();
        let mut m = engine_manifest();
        m["tuning"] = json!({
            "platform_model": { "model_id": model.to_string(), "dataset_id": dataset.to_string(),
                "run_type": "training", "status": "valid", "rights_verification": "live_unwithdrawn_grant" },
            "measured_gap": { "evaluation_digest": "f".repeat(64), "gate": "quality" },
        });
        m
    };
    let admitted_withdrawn = model(withdrew_first, 7);
    let trained_before_withdrawal = model(withdrew_later, 1);
    let (ok, said) = try_promote(&passing_report(&version), &admitted_withdrawn);
    assert!(
        !ok && said.contains("dataset_rights_not_effective"),
        "{said}"
    );
    assert!(said.contains(&withdrew_first.to_string()), "{said}");
    assert!(!out.exists());
    // A model trained under active permission is not retired by a later withdrawal.
    let (ok, said) = try_promote(&passing_report(&version), &trained_before_withdrawal);
    assert!(ok, "{said}");
    let rec: Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    assert_eq!(
        rec["rights"]["verification"],
        "granted_unwithdrawn_at_admission_and_training"
    );
}

// ---- Conversation retention (`src/conversation_retention.rs`, onboarding.md "Conversation retention") ----

fn count(api: &mut Api, sql: &str) -> i64 {
    api.db.query(sql, &[]).unwrap().rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap()
}

/// Make every stored turn and conversation `days` older.
fn age(api: &mut Api, days: i64) {
    api.db
        .batch_execute(&format!(
            "update dave_turns set created_at = created_at - interval '{days} days';
             update dave_conversations set created_at = created_at - interval '{days} days'"
        ))
        .unwrap();
}

fn retention(api: &Api, a: &Agent, method: &str, path: &str, days: Option<Value>) -> Reply {
    let body = days.map(|d| json!({ "days": d }));
    call(
        &format!("{}/v1/dave/retention{path}", api.origin),
        method,
        Some(&a.token),
        None,
        body.as_ref(),
    )
}

/// What one run of the retention flow saw.
struct Flow {
    /// The turns' policy versions, in order, once both messages are recorded.
    versions: Vec<String>,
    first: Value,
    turns_after_first: i64,
    second: Value,
    turns_after_second: i64,
    conversations_after_second: i64,
    ledger_before: usize,
    ledger_after: usize,
    expire_audits: Vec<Value>,
}

/// A tenant sends a message under the deployment's window (version 0), sets 90 days (version 1), and sends another.
/// Both age 40 days and the job runs: only the version 0 message is past its window. They age 60 more days and the
/// job runs again: the second message and the now empty conversation go.
fn retention_flow(api: &mut Api) -> Flow {
    let a = claim(&api.origin);
    let id = open(api, &a, "onboarding")["conversation_id"]
        .as_str()
        .unwrap()
        .to_string();
    let owed = say(api, &a, &id, Some("k0"), "Hello Dave.");
    assert_eq!(owed.status, 402, "{}", owed.body);
    pay(
        owed.json()["billing_url"].as_str().unwrap(),
        &a,
        &api.origin,
        250,
    );
    let r = say(api, &a, &id, Some("k1"), "Hello Dave.");
    assert_eq!(r.status, 201, "{}", r.body);

    // The tenant has no policy: the deployment's window answers, as version 0.
    let r = retention(api, &a, "GET", "", None);
    assert_eq!(r.status, 200, "{}", r.body);
    let (got, window) = (r.json(), 30);
    assert_eq!(
        (got["version"].as_i64(), got["days"].as_i64()),
        (Some(0), Some(window))
    );
    assert_eq!(got["default"], true);
    // The window is bounded to 1..90 days: nothing outside it is stored.
    for bad in [json!(0), json!(91), json!(-1), json!("30"), json!(null)] {
        let r = retention(api, &a, "POST", "", Some(bad.clone()));
        assert_eq!(r.status, 400, "{bad}: {}", r.body);
        assert_eq!(r.json()["error"], "retention_out_of_bounds");
    }
    assert_eq!(count(api, "select count(*)::text from dave_retention"), 0);
    let r = retention(api, &a, "POST", "", Some(json!(90)));
    assert_eq!(
        (r.status, r.json()["version"].as_i64()),
        (200, Some(1)),
        "{}",
        r.body
    );
    // A caller with no token is refused.
    let r = call(
        &format!("{}/v1/dave/retention", api.origin),
        "GET",
        None,
        None,
        None,
    );
    assert_eq!(r.status, 401, "{}", r.body);

    let r = say(api, &a, &id, Some("k2"), "Hello again, Dave.");
    assert_eq!(r.status, 201, "{}", r.body);
    let versions = api
        .db
        .query(
            "select retention_version::text from dave_turns order by created_at",
            &[],
        )
        .unwrap()
        .rows
        .into_iter()
        .map(|r| r[0].clone().unwrap())
        .collect::<Vec<_>>();
    let ledger_before = ledger(api, &a.tenant).len();

    age(api, 40);
    let r = retention(api, &a, "POST", "/expire", None);
    assert_eq!(r.status, 200, "{}", r.body);
    let first = r.json();
    let turns_after_first = count(api, "select count(*)::text from dave_turns");

    age(api, 60);
    let r = retention(api, &a, "POST", "/expire", None);
    assert_eq!(r.status, 200, "{}", r.body);
    let second = r.json();
    let turns_after_second = count(api, "select count(*)::text from dave_turns");
    let conversations_after_second = count(api, "select count(*)::text from dave_conversations");
    let ledger_after = ledger(api, &a.tenant).len();

    // A policy change is a version of its own, audited, and the history keeps both.
    let r = retention(api, &a, "POST", "", Some(json!(1)));
    assert_eq!(
        (r.status, r.json()["version"].as_i64()),
        (200, Some(2)),
        "{}",
        r.body
    );
    let got = retention(api, &a, "GET", "", None).json();
    assert_eq!(
        (got["version"].as_i64(), got["days"].as_i64()),
        (Some(2), Some(1))
    );
    assert_eq!(got["history"].as_array().unwrap().len(), 2);
    let sets = api
        .db
        .query(
            "select detail::text from audit_log where action = 'dave.retention.set' order by id",
            &[],
        )
        .unwrap()
        .rows;
    assert_eq!(sets.len(), 2);
    let set: Value = serde_json::from_str(sets[0][0].as_deref().unwrap()).unwrap();
    assert_eq!(
        (&set["tenant_id"], &set["version"], &set["days"]),
        (&json!(a.tenant), &json!("1"), &json!(90))
    );

    let expire_audits = api
        .db
        .query(
            "select detail::text from audit_log where action = 'dave.retention.expire' order by id",
            &[],
        )
        .unwrap()
        .rows
        .into_iter()
        .map(|r| serde_json::from_str(r[0].as_deref().unwrap()).unwrap())
        .collect();
    assert_eq!(first["version"], 1);
    Flow {
        versions,
        first,
        turns_after_first,
        second,
        turns_after_second,
        conversations_after_second,
        ledger_before,
        ledger_after,
        expire_audits,
    }
}

/// A conversation past its window is deleted and its usage events stay. A change of policy is a new version that
/// applies only to messages recorded after it. Each run writes an audit entry with the tenant, the version and the
/// count. Defeat run: the build that skips the retention step leaves every message in place, so the same
/// assertions fail.
#[test]
fn conversations_past_the_window_are_deleted_audited_and_leave_their_usage_events() {
    let pg = melt_runtime::testpg::start();
    let fake = FakeProvider::start();
    let mut api = start_api(&pg, "dave_retention", &fake);
    let f = retention_flow(&mut api);
    assert_eq!(f.versions, ["0", "1"]);
    // 40 days: the version 0 message (30 days) is past its window. The version 1 message (90 days) is not.
    assert_eq!(
        f.first["removed"],
        json!({ "messages": 1, "conversations": 0 })
    );
    assert_eq!(f.turns_after_first, 1);
    // 100 days: the version 1 message goes, and then the empty conversation.
    assert_eq!(
        f.second["removed"],
        json!({ "messages": 1, "conversations": 1 })
    );
    assert_eq!((f.turns_after_second, f.conversations_after_second), (0, 0));
    // Usage events stay.
    assert_eq!((f.ledger_before, f.ledger_after), (2, 2));
    // One audit entry per run: the tenant, the policy version, the count removed.
    assert_eq!(f.expire_audits.len(), 2);
    assert_eq!(f.expire_audits[0]["version"], 1);
    assert_eq!(f.expire_audits[0]["removed"], 1);
    assert_eq!(f.expire_audits[1]["removed"], 1);
    assert_eq!(f.expire_audits[1]["conversations_removed"], 1);
    assert!(f.expire_audits[0]["tenant_id"].as_str().is_some());

    // Defeat run.
    let mut api = start_api(&pg, "dave_retention_defeat", &fake);
    let cmd = platform_cmd_of(
        common::defeat::build(),
        &pg,
        "dave_retention_defeat",
        &api._dir.0,
        &fake.base_url,
        DAVE_MODEL,
    );
    let port = common::defeat::respawn(&mut api.child, cmd, "skip-conversation-retention");
    api.origin = format!("http://127.0.0.1:{port}");
    let f = retention_flow(&mut api);
    assert_eq!(
        (
            f.turns_after_first,
            f.turns_after_second,
            f.conversations_after_second
        ),
        (2, 2, 1),
        "without the retention step nothing is deleted, so the assertions above fail"
    );
}

/// Dave does not start without a window: a deployment window outside 1 to 90 days, or not a number, refuses to
/// start. One inside it starts, and a tenant with no policy gets it as version 0.
#[test]
fn dave_refuses_to_start_without_a_valid_retention_window() {
    let pg = melt_runtime::testpg::start();
    let fake = FakeProvider::start();
    let api = start_api(&pg, "dave_retention_start", &fake);
    let cmd = || {
        platform_cmd(
            &pg,
            "dave_retention_start",
            &api._dir.0,
            &fake.base_url,
            DAVE_MODEL,
        )
    };
    for bad in ["0", "91", "-1", "thirty", "1.5"] {
        let refused = common::try_spawn_ready(cmd().env("PLATFORM_DAVE_RETENTION_DAYS", bad));
        assert!(refused.is_err(), "a window of {bad:?} started");
    }
    let refused = common::try_spawn_ready(cmd().env("PLATFORM_DAVE_RETENTION_SWEEP_SECS", "0"));
    assert!(refused.is_err(), "a sweep of 0 seconds started");
    let (mut child, port) = common::spawn_ready(cmd().env("PLATFORM_DAVE_RETENTION_DAYS", "7"));
    let a = claim(&format!("http://127.0.0.1:{port}"));
    let got = call(
        &format!("http://127.0.0.1:{port}/v1/dave/retention"),
        "GET",
        Some(&a.token),
        None,
        None,
    )
    .json();
    assert_eq!(
        (got["version"].as_i64(), got["days"].as_i64()),
        (Some(0), Some(7))
    );
    let _ = child.kill();
    let _ = child.wait();
}

/// The worker deletes expired messages on its own schedule, with no caller, and audits the run under the system
/// actor.
#[test]
fn the_worker_deletes_expired_messages_on_its_schedule_and_audits_the_run() {
    let pg = melt_runtime::testpg::start();
    let fake = FakeProvider::start();
    let mut api = start_api(&pg, "dave_retention_sweep", &fake);
    let cmd = platform_cmd(
        &pg,
        "dave_retention_sweep",
        &api._dir.0,
        &fake.base_url,
        DAVE_MODEL,
    );
    let mut cmd = cmd;
    let _ = api.child.kill();
    let _ = api.child.wait();
    let (child, port) = common::spawn_ready(cmd.env("PLATFORM_DAVE_RETENTION_SWEEP_SECS", "1"));
    api.child = child;
    api.origin = format!("http://127.0.0.1:{port}");
    let a = claim(&api.origin);
    let id = open(&api, &a, "support")["conversation_id"]
        .as_str()
        .unwrap()
        .to_string();
    api.db
        .batch_execute(&format!(
            "insert into dave_turns (conversation_id, request_key, message, reply, created_at)
             values ('{id}', 'old', 'm', '{{}}'::jsonb, now() - interval '31 days');
             insert into dave_turns (conversation_id, request_key, message, reply)
             values ('{id}', 'new', 'm', '{{}}'::jsonb)"
        ))
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while count(&mut api, "select count(*)::text from dave_turns") != 1 {
        assert!(std::time::Instant::now() < deadline, "the sweep never ran");
        std::thread::sleep(Duration::from_millis(250));
    }
    let row = api
        .db
        .query(
            "select actor_id, detail::text from audit_log where action = 'dave.retention.expire' order by id limit 1",
            &[],
        )
        .unwrap()
        .rows;
    assert_eq!(row[0][0].as_deref(), Some("system:platform-retention"));
    let detail: Value = serde_json::from_str(row[0][1].as_deref().unwrap()).unwrap();
    assert_eq!(
        (&detail["tenant_id"], &detail["removed"]),
        (&json!(a.tenant), &json!(1))
    );
}

// ---- Provider-neutral routing (feature platform-dave-routing-provider-neutral) ----
//
// Dave takes a provider list from `PLATFORM_DAVE_PROVIDERS_FILE`. Both providers here are fakes on loopback. No
// real vendor is named or contacted.

/// Relaunch Platform on the provider list `providers` (name and fake), in order, optionally as the defeat build
/// with `hook` armed. The single-engine settings are removed, because the list replaces them.
fn relaunch_routed(
    api: &mut Api,
    pg: &TestPg,
    db: &str,
    providers: &[(&str, &FakeProvider)],
    hook: Option<&str>,
) {
    let list: Vec<Value> = providers
        .iter()
        .map(|(name, f)| json!({ "provider": name, "base_url": f.base_url, "model": DAVE_MODEL }))
        .collect();
    relaunch_listed(api, pg, db, list, hook, 1);
}

/// Relaunch Platform on the provider list `list`, written as `PLATFORM_DAVE_PROVIDERS_FILE`, with a model call
/// limit of `timeout_secs`, optionally as the defeat build with `hook` armed.
fn relaunch_listed(
    api: &mut Api,
    pg: &TestPg,
    db: &str,
    list: Vec<Value>,
    hook: Option<&str>,
    timeout_secs: u64,
) {
    let file = api._dir.0.join("providers.json");
    std::fs::write(&file, json!({ "providers": list }).to_string()).unwrap();
    let _ = api.child.kill();
    let _ = api.child.wait();
    let exe = if hook.is_some() {
        common::defeat::build()
    } else {
        common::defeat::shipped()
    };
    let mut cmd = platform_cmd_of(exe, pg, db, &api._dir.0, "http://unused", DAVE_MODEL);
    for n in [
        "PLATFORM_DAVE_PROVIDER",
        "PLATFORM_DAVE_BASE_URL",
        "PLATFORM_DAVE_MODEL",
        "PLATFORM_DAVE_API_KEY_FILE",
    ] {
        cmd.env_remove(n);
    }
    cmd.env("PLATFORM_DAVE_PROVIDERS_FILE", &file)
        .env("PLATFORM_DAVE_TIMEOUT_SECS", timeout_secs.to_string());
    if let Some(h) = hook {
        cmd.env(common::defeat::ENV, h);
    }
    let (child, port) = common::spawn_ready(&mut cmd);
    api.child = child;
    api.origin = format!("http://127.0.0.1:{port}");
}

fn refusal() -> Value {
    let mut r = completion("I cannot help with that.", Value::Null, 5, 5);
    r["choices"][0]["message"]["refusal"] = json!("I cannot help with that.");
    r
}

fn rows_for(api: &mut Api, tenant: &str, key: &str) -> Vec<Vec<Option<String>>> {
    ledger(api, tenant)
        .into_iter()
        .filter(|r| r[0].as_deref().is_some_and(|k| k.contains(key)))
        .collect()
}

#[test]
fn dave_routes_to_the_next_listed_provider_and_meters_each_reply_once() {
    let (a, b) = (FakeProvider::start(), FakeProvider::start());
    let pg = melt_runtime::testpg::start();
    let mut api = start_api(&pg, "dave_routed", &a);
    relaunch_routed(
        &mut api,
        &pg,
        "dave_routed",
        &[("fake-a", &a), ("fake-b", &b)],
        None,
    );
    let agent = claim(&api.origin);
    let conv = open(&api, &agent, "onboarding");
    let id = conv["conversation_id"].as_str().unwrap().to_string();
    // A new conversation reports the first listed provider.
    assert_eq!(conv["provider"], "fake-a");

    let r = say(&api, &agent, &id, Some("k0"), "Hello Dave.");
    assert_eq!(r.status, 402, "{}", r.body);
    let billing_url = r.json()["billing_url"].as_str().unwrap().to_string();
    pay(&billing_url, &agent, &api.origin, 1000);

    // A answers an error: the reply comes from B and is metered once, under B's name.
    a.push(500, json!({ "error": "down" }));
    let r = say(&api, &agent, &id, Some("k1"), "Hello Dave.");
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["usage"]["provider"], "fake-b");
    assert_eq!((a.count(), b.count()), (1, 1), "A asked first, then B");
    let rows = rows_for(&mut api, &agent.tenant, "k1");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0][1].as_deref(), Some("fake-b"));

    // A retried request replays the stored reply: no provider is asked and nothing is metered again.
    let again = say(&api, &agent, &id, Some("k1"), "Hello Dave.");
    assert_eq!(again.status, 200, "{}", again.body);
    assert_eq!((a.count(), b.count()), (1, 1));
    assert_eq!(rows_for(&mut api, &agent.tenant, "k1").len(), 1);

    // A timeout on A fails over too. A holds its answer past the one-second limit.
    a.delay(Duration::from_secs(3));
    let r = say(&api, &agent, &id, Some("k2"), "Hello Dave.");
    a.delay(Duration::ZERO);
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["usage"]["provider"], "fake-b");
    assert_eq!(rows_for(&mut api, &agent.tenant, "k2").len(), 1);

    // A refusal on A fails over as well.
    a.push(200, refusal());
    let r = say(&api, &agent, &id, Some("k3"), "Hello Dave.");
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["usage"]["provider"], "fake-b");

    // A fails mid-reply: it answers 200 with the text but the token counts are cut off, as a stream that ends
    // before its usage chunk. The partial reply is dropped, B answers, and the reply is billed once, under B.
    let mut cut = completion("A half reply", Value::Null, 5, 5);
    cut.as_object_mut().unwrap().remove("usage");
    a.push(200, cut);
    let r = say(&api, &agent, &id, Some("k3b"), "Hello Dave.");
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["usage"]["provider"], "fake-b");
    assert!(!r.body.contains("A half reply"), "{}", r.body);
    let rows = rows_for(&mut api, &agent.tenant, "k3b");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0][1].as_deref(), Some("fake-b"));

    // Every listed provider fails: a named error, and nothing is metered.
    let before = ledger(&mut api, &agent.tenant).len();
    a.push(500, json!({}));
    b.push(200, refusal());
    let r = say(&api, &agent, &id, Some("k4"), "Hello Dave.");
    assert_eq!(r.status, 502, "{}", r.body);
    assert_eq!(r.json()["error"], "model_providers_exhausted");
    assert_eq!(ledger(&mut api, &agent.tenant).len(), before);
    // The same request retried once the providers are well is answered by A and metered once.
    let r = say(&api, &agent, &id, Some("k4"), "Hello Dave.");
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["usage"]["provider"], "fake-a");
    let rows = rows_for(&mut api, &agent.tenant, "k4");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(ledger(&mut api, &agent.tenant).len(), before + 1);

    // Reordering the list is a configuration change only: the same binary now serves B first.
    relaunch_routed(
        &mut api,
        &pg,
        "dave_routed",
        &[("fake-b", &b), ("fake-a", &a)],
        None,
    );
    let conv = open(&api, &agent, "onboarding");
    assert_eq!(conv["provider"], "fake-b");
    let id = conv["conversation_id"].as_str().unwrap().to_string();
    let r = say(&api, &agent, &id, Some("k5"), "Hello Dave.");
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["usage"]["provider"], "fake-b");
    // Removing B leaves A alone.
    relaunch_routed(&mut api, &pg, "dave_routed", &[("fake-a", &a)], None);
    let id = open(&api, &agent, "onboarding")["conversation_id"]
        .as_str()
        .unwrap()
        .to_string();
    let r = say(&api, &agent, &id, Some("k6"), "Hello Dave.");
    assert_eq!(r.json()["usage"]["provider"], "fake-a");

    // Defeat run: meter every provider asked. A failover now meters twice.
    relaunch_routed(
        &mut api,
        &pg,
        "dave_routed",
        &[("fake-a", &a), ("fake-b", &b)],
        Some("meter-every-attempt"),
    );
    let id = open(&api, &agent, "onboarding")["conversation_id"]
        .as_str()
        .unwrap()
        .to_string();
    a.push(500, json!({}));
    let r = say(&api, &agent, &id, Some("k7"), "Hello Dave.");
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(
        rows_for(&mut api, &agent.tenant, "k7").len(),
        2,
        "with the defeat hook a failover meters twice, so the one-row assertions above fail"
    );
}

/// The list is read at start. A bad list refuses to start, so a typo never routes to a half-read list.
#[test]
fn dave_refuses_to_start_on_a_bad_provider_list() {
    let pg = melt_runtime::testpg::start();
    let fake = FakeProvider::start();
    let api = start_api(&pg, "dave_routed_bad", &fake);
    let file = api._dir.0.join("bad.json");
    let one = json!({ "provider": "p", "base_url": fake.base_url, "model": DAVE_MODEL });
    for bad in [
        json!({ "providers": [] }),
        json!({ "providers": [one, one] }),
        json!({ "providers": [{ "provider": "p", "base_url": "http://example.com/v1", "model": "m" }] }),
        json!({ "providers": [one], "extra": 1 }),
    ] {
        std::fs::write(&file, bad.to_string()).unwrap();
        let mut cmd = platform_cmd(
            &pg,
            "dave_routed_bad",
            &api._dir.0,
            "http://unused",
            DAVE_MODEL,
        );
        cmd.env("PLATFORM_DAVE_PROVIDERS_FILE", &file);
        // Set beside the single engine: refused too.
        assert!(common::try_spawn_ready(&mut cmd).is_err(), "{bad}");
        for n in [
            "PLATFORM_DAVE_PROVIDER",
            "PLATFORM_DAVE_BASE_URL",
            "PLATFORM_DAVE_MODEL",
            "PLATFORM_DAVE_API_KEY_FILE",
        ] {
            cmd.env_remove(n);
        }
        assert!(common::try_spawn_ready(&mut cmd).is_err(), "{bad}");
    }
}

// ---- Real local open-weights providers (feature platform-dave-real-provider-evidence-optional) ----
//
// Owner decision 11 December 2026: the real providers are OpenAI-compatible inference servers this host runs,
// llama.cpp's `llama-server` with small open-weights models, one server per model, each model pinned by the
// sha256 digest of its file. The evidence tier is "local-open-model-providers" (platform/docs/prd.md, "Service
// catalog"). The owner's rented providers stay optional. The test is `#[ignore]` and declared
// in ci/not-run-in-ci.tsv, because the CI image carries neither the server nor a model. It fails, never skips,
// when either is missing. A hand run:
//
//   PLATFORM_DAVE_LLAMA_SERVER=<path to llama-server> \
//   PLATFORM_DAVE_LOCAL_MODELS=<first.gguf>:<second.gguf> \
//   cargo test -p superfield-platform --test dave -- --ignored --nocapture --exact \
//     dave_answers_through_each_local_open_weights_provider_and_an_outage_fails_over_with_one_bill

/// The model files the local providers serve, pinned by the sha256 of the file, as platform/docs/prd.md "Service
/// catalog" lists them. A model file with another digest is refused.
const PINNED_MODELS: [(&str, &str); 2] = [
    (
        "qwen2.5-0.5b-instruct-q4_k_m",
        "74a4da8c9fdbcd15bd1f6d01d621410d31c6fc00986f5eb687824e7b93d7a9db",
    ),
    (
        "smollm2-360m-instruct-q8_0",
        "48ab3034d0dd401fbc721eb1df3217902fee7dab9078992d66431f09b7750201",
    ),
];

/// The sha256 of the file at `path`, in hex.
fn file_sha256(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    use std::io::Read as _;
    let mut f = std::fs::File::open(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    hex::encode(h.finalize())
}

/// The value of the hand run's setting `name`. Missing is a failure, never a skip.
fn hand_run_setting(name: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| {
            panic!("{name} is not set: this hand run needs it (see the comment above the test)")
        })
}

/// One running `llama-server` on loopback, serving one pinned model under the ID `<pin name>@sha256:<digest>`, so
/// the ledger row names the model and its digest, and requiring the key in `key_file` on every completion.
struct LocalProvider {
    name: String,
    model: String,
    base_url: String,
    child: Option<Child>,
}

impl LocalProvider {
    fn start(server: &Path, model: &Path, key_file: &Path, log_dir: &Path) -> LocalProvider {
        let digest = file_sha256(model);
        let Some((pin, _)) = PINNED_MODELS.iter().find(|(_, d)| *d == digest) else {
            panic!(
                "{} has sha256 {digest}, which no pin in PINNED_MODELS names",
                model.display()
            );
        };
        let name = format!("local-{pin}");
        let id = format!("{pin}@sha256:{digest}");
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let log = log_dir.join(format!("{name}.log"));
        let child = Command::new(server)
            .arg("--model")
            .arg(model)
            .args(["--host", "127.0.0.1", "--port", &port.to_string()])
            .args([
                "--alias",
                &id,
                "--jinja",
                "--ctx-size",
                "8192",
                "--threads",
                "4",
            ])
            .arg("--api-key-file")
            .arg(key_file)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap_or_else(|e| panic!("start {}: {e}", server.display()));
        let mut p = LocalProvider {
            name,
            model: id,
            base_url: format!("http://127.0.0.1:{port}/v1"),
            child: Some(child),
        };
        // `/health` answers 200 once the model is loaded.
        let health = format!("http://127.0.0.1:{port}/health");
        let deadline = std::time::Instant::now() + Duration::from_secs(180);
        loop {
            if ureq::get(&health).call().is_ok() {
                break;
            }
            if let Some(status) = p.child.as_mut().unwrap().try_wait().unwrap() {
                panic!(
                    "llama-server for {} exited ({status}): {}",
                    p.name,
                    std::fs::read_to_string(&log).unwrap_or_default()
                );
            }
            assert!(
                std::time::Instant::now() < deadline,
                "llama-server for {} was not healthy in 180 s",
                p.name
            );
            std::thread::sleep(Duration::from_millis(500));
        }
        p
    }

    /// The provider list entry Dave routes to, with the key file outside the repository.
    fn entry(&self, key_file: &Path) -> Value {
        json!({
            "provider": self.name,
            "base_url": self.base_url,
            "model": self.model,
            "api_key_file": key_file,
        })
    }

    /// The outage: the server process is killed, so its port refuses connections.
    fn stop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for LocalProvider {
    fn drop(&mut self) {
        self.stop();
    }
}

#[test]
#[ignore = "a hand run: needs llama-server and two open-weights model files (ci/not-run-in-ci.tsv)"]
fn dave_answers_through_each_local_open_weights_provider_and_an_outage_fails_over_with_one_bill() {
    let server = PathBuf::from(hand_run_setting("PLATFORM_DAVE_LLAMA_SERVER"));
    let models: Vec<PathBuf> =
        std::env::split_paths(&hand_run_setting("PLATFORM_DAVE_LOCAL_MODELS")).collect();
    assert!(
        models.len() >= 2,
        "PLATFORM_DAVE_LOCAL_MODELS names at least two models, one per provider"
    );
    let db = "dave_local_providers";
    let pg = melt_runtime::testpg::start();
    // The test credential: a fresh key in a 0600 file in the test's own directory, outside the repository.
    // Platform reads it from there, and every llama-server requires it.
    let key = format!("local-provider-key-{}", uuid::Uuid::new_v4().simple());
    let mut api = start_api_on(&pg, db, "http://127.0.0.1:9/v1", DAVE_MODEL, key.clone());
    let key_file = api._dir.0.join("provider.key");
    let log_dir = api._dir.0.clone();
    let mut providers: Vec<LocalProvider> = models
        .iter()
        .map(|m| LocalProvider::start(&server, m, &key_file, &log_dir))
        .collect();
    let names: Vec<String> = providers.iter().map(|p| p.name.clone()).collect();
    for p in &providers {
        println!("provider {} serves {} at {}", p.name, p.model, p.base_url);
        // The credential is enforced by the real server: a completion without it is refused.
        let bare = ureq::post(&format!("{}/chat/completions", p.base_url))
            .set("Content-Type", "application/json")
            .send_string(&json!({ "model": p.model, "messages": [] }).to_string());
        assert!(
            matches!(bare, Err(ureq::Error::Status(401, _))),
            "{} answered a call without the key: {bare:?}",
            p.name
        );
    }
    // CPU inference: one model call may take tens of seconds, under the test client's 60 s.
    let timeout = 50;
    let listed = |order: &[usize], ps: &[LocalProvider]| -> Vec<Value> {
        order.iter().map(|&i| ps[i].entry(&key_file)).collect()
    };
    let all: Vec<usize> = (0..providers.len()).collect();
    relaunch_listed(&mut api, &pg, db, listed(&all, &providers), None, timeout);
    let agent = claim(&api.origin);
    let conv = open(&api, &agent, "onboarding");
    assert_eq!(conv["provider"], names[0].as_str());
    let id = conv["conversation_id"].as_str().unwrap().to_string();
    let r = say(&api, &agent, &id, Some("pay"), "Hello Dave.");
    assert_eq!(r.status, 402, "{}", r.body);
    let billing_url = r.json()["billing_url"].as_str().unwrap().to_string();
    pay(&billing_url, &agent, &api.origin, 10_000);

    // Each provider in turn is listed first and answers a real reply, metered once under its own name.
    for i in 0..providers.len() {
        let mut order = all.clone();
        order.rotate_left(i);
        relaunch_listed(&mut api, &pg, db, listed(&order, &providers), None, timeout);
        let id = open(&api, &agent, "onboarding")["conversation_id"]
            .as_str()
            .unwrap()
            .to_string();
        let k = format!("each-{i}");
        let r = say(
            &api,
            &agent,
            &id,
            Some(&k),
            "Hello Dave. What do I do first?",
        );
        assert_eq!(r.status, 201, "{}", r.body);
        let body = r.json();
        let usage = &body["usage"];
        assert_eq!(usage["provider"], names[i].as_str(), "{}", r.body);
        assert_eq!(usage["model_id"], providers[i].model.as_str(), "{}", r.body);
        let (input, output) = (
            usage["input_tokens"].as_u64().unwrap(),
            usage["output_tokens"].as_u64().unwrap(),
        );
        assert!(input > 0 && output > 0, "{}", r.body);
        let rows = rows_for(&mut api, &agent.tenant, &k);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0][1].as_deref(), Some(names[i].as_str()));
        assert_eq!(rows[0][2].as_deref(), Some(providers[i].model.as_str()));
        assert_eq!(rows[0][3].as_deref(), Some(input.to_string().as_str()));
        assert_eq!(rows[0][4].as_deref(), Some(output.to_string().as_str()));
        println!(
            "reply through {}: {input} in, {output} out, ledger row {:?}, text {:?}",
            names[i], rows[0], body["reply"]
        );
        // A retried request replays the stored reply and meters nothing more.
        let again = say(
            &api,
            &agent,
            &id,
            Some(&k),
            "Hello Dave. What do I do first?",
        );
        assert_eq!(again.status, 200, "{}", again.body);
        assert_eq!(rows_for(&mut api, &agent.tenant, &k).len(), 1);
    }

    // Defeat run: a wrong key for the first provider. The real server refuses it, and with no other provider
    // listed Dave answers the named error and bills nothing.
    let wrong_key_file = api._dir.0.join("wrong-provider.key");
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::write(&wrong_key_file, format!("wrong-{key}")).unwrap();
        std::fs::set_permissions(&wrong_key_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    relaunch_listed(
        &mut api,
        &pg,
        db,
        vec![providers[0].entry(&wrong_key_file)],
        None,
        timeout,
    );
    let id = open(&api, &agent, "onboarding")["conversation_id"]
        .as_str()
        .unwrap()
        .to_string();
    let before = ledger(&mut api, &agent.tenant).len();
    let r = say(&api, &agent, &id, Some("wrong-key"), "Hello Dave.");
    assert_eq!(r.status, 502, "{}", r.body);
    assert_eq!(r.json()["error"], "model_providers_exhausted");
    assert_eq!(ledger(&mut api, &agent.tenant).len(), before);
    println!(
        "wrong key for {}: 502 model_providers_exhausted, ledger unchanged at {before} rows",
        names[0]
    );

    // The outage: the first listed provider's server is stopped. The reply comes from the next, billed once.
    relaunch_listed(&mut api, &pg, db, listed(&all, &providers), None, timeout);
    providers[0].stop();
    let id = open(&api, &agent, "onboarding")["conversation_id"]
        .as_str()
        .unwrap()
        .to_string();
    let r = say(&api, &agent, &id, Some("outage"), "Hello Dave.");
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(
        r.json()["usage"]["provider"],
        names[1].as_str(),
        "{}",
        r.body
    );
    let rows = rows_for(&mut api, &agent.tenant, "outage");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0][1].as_deref(), Some(names[1].as_str()));
    println!(
        "outage of {}: answered by {}, one ledger row {:?}",
        names[0], names[1], rows[0]
    );

    // Every listed provider down: the named error, and nothing is billed.
    for p in providers.iter_mut().skip(1) {
        p.stop();
    }
    let before = ledger(&mut api, &agent.tenant).len();
    let r = say(&api, &agent, &id, Some("all-down"), "Hello Dave.");
    assert_eq!(r.status, 502, "{}", r.body);
    assert_eq!(r.json()["error"], "model_providers_exhausted");
    assert_eq!(ledger(&mut api, &agent.tenant).len(), before);
    println!(
        "every provider down: 502 model_providers_exhausted, ledger unchanged at {before} rows"
    );

    // Defeat run: the build that meters every provider asked. With the first provider still down, the same
    // failover now bills twice, so the one-row assertions above would fail against it.
    providers[1] = LocalProvider::start(&server, &models[1], &key_file, &log_dir);
    relaunch_listed(
        &mut api,
        &pg,
        db,
        listed(&all, &providers),
        Some("meter-every-attempt"),
        timeout,
    );
    let id = open(&api, &agent, "onboarding")["conversation_id"]
        .as_str()
        .unwrap()
        .to_string();
    let r = say(&api, &agent, &id, Some("defeat"), "Hello Dave.");
    assert_eq!(r.status, 201, "{}", r.body);
    let rows = rows_for(&mut api, &agent.tenant, "defeat");
    assert_eq!(
        rows.len(),
        2,
        "with the defeat hook a failover meters twice, so the one-row assertions above fail: {rows:?}"
    );
    println!(
        "defeat run (meter-every-attempt): the failover billed {} rows",
        rows.len()
    );
}
