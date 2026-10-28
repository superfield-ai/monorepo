//! The new-user journey: claim, billing decision, a Dave conversation, and a first push, each on the ledger.
//!
//! The journey runs against any Platform [`Target`]. A new user claims an agent address with a P-256 key over
//! HTTP. The claim signs CCSD's domain followed by the challenge, as the `sf` CLI does, so no `ccsd` daemon is
//! needed. The browser that paired proves its installation key to pay at the billing page, and the cookie for
//! that call is carried by [`send`], which trusts the target's authority the way [`Target::call`] does.
//!
//! Billing rule: every billable operation writes a usage event, and a Dave reply is billable
//! (`platform/docs/billing.md`, "Billing ledger"). A git push is not a billable operation, so the push is not
//! proved on the billing ledger. It is proved on the audit log: the `git.push` row that the Git edge writes for
//! each push (`platform/src/git_audit.rs`).

use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_cred::ccsd::SIGN_DOMAIN;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::Signature;
use serde_json::{json, Value};

use super::fake_provider::{completion, FakeProvider};
use super::onboarding::Dir;
use super::{git_ok_at, write_file, Target};
use crate::common::browser::Browser;
use crate::common::trust;

/// The provider name Dave's configuration names, and the one the usage ledger records.
pub const DAVE_PROVIDER: &str = "fake-provider";
/// The model ID Dave pins. The ledger records it for each reply.
pub const DAVE_MODEL: &str = "test/open-weights-1";
/// The price file for a test Platform: one Dave reply costs 1.00 USD.
pub const PRICES_JSON: &str = r#"{"version":1,"currency":"USD","prices":[{"service":"dave","unit":"reply","unit_price_minor":100}]}"#;

/// The `environment:` lines that configure Dave's provider in a compose service, six spaces deep, each ending
/// in a newline. The deployed harness mounts the provider key as the `/run/secrets/dave-key` secret.
pub fn dave_env(base_url: &str) -> String {
    format!(
        "      PLATFORM_DAVE_PROVIDER: \"{DAVE_PROVIDER}\"\n\
         \x20     PLATFORM_DAVE_BASE_URL: \"{base_url}\"\n\
         \x20     PLATFORM_DAVE_MODEL: \"{DAVE_MODEL}\"\n\
         \x20     PLATFORM_DAVE_API_KEY_FILE: \"/run/secrets/dave-key\"\n"
    )
}

/// One HTTP answer that carries a browser cookie in and a `Set-Cookie` out. [`Target::call`] has neither.
struct Sent {
    status: u16,
    cookie: Option<String>,
    body: Value,
}

/// One request on `url` with an optional cookie. The target's authority is trusted, and verification stays on.
fn send(t: &Target, method: &str, url: &str, cookie: Option<&str>, body: Option<&Value>) -> Sent {
    let mut builder = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .redirects(0);
    if let Some(ca) = &t.ca {
        let config = trust::client_config(ca).unwrap_or_else(|e| panic!("{e}"));
        builder = builder.tls_config(config);
    }
    let mut req = builder
        .build()
        .request(method, url)
        .set("Accept", "application/json");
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
        Err(e) => panic!("{method} {url}: {e}"),
    };
    let status = res.status();
    let cookie = res
        .header("set-cookie")
        .map(|c| c.split(';').next().unwrap_or_default().trim().to_string());
    let text = res.into_string().unwrap();
    Sent {
        status,
        cookie,
        body: serde_json::from_str(&text).unwrap_or(Value::Null),
    }
}

/// The new user's agent after its claim: its session token, its agent, its tenant, and its paired browser.
struct NewUser {
    browser: Browser,
    address: String,
    token: String,
    agent_id: String,
    tenant: String,
}

/// A browser pairs, then a new agent claims the address with its own P-256 key. The agent's `agents` row and
/// its pairing row must both name the new agent.
fn claim(t: &Target) -> NewUser {
    let browser = Browser::new();
    let paired = t.call(
        "POST",
        "/v1/pairings",
        None,
        Some(&json!({ "public_key": browser.public_b64() })),
    );
    assert_eq!(paired.status, 201, "pair: {}", paired.text());
    let address = paired.json()["address"].as_str().unwrap().to_string();

    let key = melt_auth::token::generate_signing_key().unwrap();
    let public = URL_SAFE_NO_PAD.encode(key.verifying_key().to_sec1_point(false).as_bytes());
    // The owner's recovery key, bound in the same claim that creates the tenant.
    let rk = crate::common::recovery::RecoveryKey::new();
    let c = t.call(
        "POST",
        "/v1/claims/challenges",
        None,
        Some(&json!({ "pairing_address": address, "public_key": public, "recovery_public_key": rk.public() })),
    );
    assert_eq!(c.status, 201, "claim challenge: {}", c.text());
    let c = c.json();
    let mut signed = SIGN_DOMAIN.to_vec();
    signed.extend(
        URL_SAFE_NO_PAD
            .decode(c["message"].as_str().unwrap())
            .unwrap(),
    );
    let sig: Signature = key.sign(&signed);
    let sig = URL_SAFE_NO_PAD.encode(sig.normalize_s().to_bytes());
    let claimed = t.call(
        "POST",
        "/v1/claims",
        None,
        Some(&json!({ "claim_id": c["claim_id"], "public_key": public, "signature": sig, "recovery_proof": rk.proof(&c) })),
    );
    assert_eq!(claimed.status, 201, "claim: {}", claimed.text());
    let token = claimed.json()["session"]["token"]
        .as_str()
        .unwrap()
        .to_string();

    let me = t.call("GET", "/v1/me", Some(&token), None);
    assert_eq!(me.status, 200, "{}", me.text());
    let me = me.json();
    let agent_id = me["agent_id"].as_str().unwrap().to_string();
    let tenant = me["tenant_id"].as_str().unwrap().to_string();

    let rows = t
        .db()
        .connect()
        .query(
            "select a.agent_id::text, a.tenant_id::text, p.claimed_by::text
             from agents a join pairings p on p.address = a.pairing_address
             where a.pairing_address = $1",
            &[Some(address.as_str())],
        )
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 1, "one agent holds {address}: {rows:?}");
    assert_eq!(rows[0][0].as_deref(), Some(agent_id.as_str()));
    assert_eq!(rows[0][1].as_deref(), Some(tenant.as_str()));
    assert_eq!(rows[0][2].as_deref(), Some(agent_id.as_str()));
    NewUser {
        browser,
        address,
        token,
        agent_id,
        tenant,
    }
}

/// The browser proves its installation key, and the session cookie comes back. Signs as WebCrypto does.
fn browser_cookie(t: &Target, browser: &Browser) -> String {
    let c = t.call(
        "POST",
        "/v1/browser-sessions/challenges",
        None,
        Some(&json!({ "public_key": browser.public_b64() })),
    );
    assert_eq!(c.status, 201, "{}", c.text());
    let c = c.json();
    let message = URL_SAFE_NO_PAD
        .decode(c["message"].as_str().unwrap())
        .unwrap();
    let signature = browser.sign_low_s(&message);
    let s = send(
        t,
        "POST",
        &t.url("/v1/browser-sessions"),
        None,
        Some(&json!({
            "challenge_id": c["challenge_id"],
            "public_key": browser.public_b64(),
            "signature": URL_SAFE_NO_PAD.encode(signature),
        })),
    );
    assert_eq!(s.status, 201, "browser session: {:?}", s.body);
    s.cookie.expect("the browser session answers its cookie")
}

/// The billing ledger view for `user`, which must answer 200.
fn billing_ledger(t: &Target, user: &NewUser) -> Value {
    let r = t.call("GET", "/v1/billing/ledger", Some(&user.token), None);
    assert_eq!(r.status, 200, "{}", r.text());
    r.json()
}

/// The billing decision, from the eligibility endpoint with no device or harness signal. The browser signal
/// alone scores one point, below the threshold of three, so the decision is pay as you go.
fn decide(t: &Target, user: &NewUser) -> String {
    let d = t.call(
        "POST",
        "/v1/billing/eligibility",
        Some(&user.token),
        Some(&json!({})),
    );
    assert_eq!(d.status, 200, "{}", d.text());
    let d = d.json();
    assert_eq!(d["version"], "sybil-v1");
    assert_eq!(d["threshold"], 3);
    assert_eq!(d["eligible"], false);
    assert!(
        d.get("offer").is_none(),
        "a pay-as-you-go decision carries no offer"
    );
    let billing_url = d["checkout"]["billing_url"].as_str().unwrap().to_string();

    // The decision is a row, and the ledger shows the same decision.
    let rows = t
        .db()
        .connect()
        .query(
            "select eligible::text, score::text, threshold::text
             from eligibility_decisions where tenant_id = $1 and decision_id = $2",
            &[Some(user.tenant.as_str()), d["decision_id"].as_str()],
        )
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0][0].as_deref(), Some("false"));
    assert_eq!(
        rows[0][1].as_deref(),
        d["score"].as_u64().map(|s| s.to_string()).as_deref()
    );
    let ledger = billing_ledger(t, user);
    assert_eq!(ledger["decision"]["eligible"], false);
    assert_eq!(ledger["decision"]["version"], "sybil-v1");
    assert_eq!(ledger["advance"]["status"], "none");
    billing_url
}

/// The person pays 2.50 at the billing page. The ledger then shows that balance.
fn pay(t: &Target, user: &NewUser, billing_url: &str) {
    let cookie = browser_cookie(t, &user.browser);
    let k = send(
        t,
        "POST",
        &format!("{billing_url}/checkout"),
        Some(&cookie),
        Some(&json!({ "prepaid_minor": 250 })),
    );
    assert_eq!(k.status, 201, "{:?}", k.body);
    let pay_url = k.body["pay_url"].as_str().unwrap().to_string();
    let paid = send(t, "POST", &pay_url, None, None);
    assert_eq!(paid.status, 200, "{:?}", paid.body);
    assert_eq!(paid.body["applied"], "new");
    let ledger = billing_ledger(t, user);
    assert_eq!(ledger["prepaid_balance_minor"], 250);
    assert_eq!(ledger["owed_minor"], 0);
}

/// The criterion-1 journey on one Platform: a new user claims an agent address, the billing decision is
/// recorded, a Dave conversation is metered, and the first push is audited. Each step asserts on a database
/// row or a ledger response, not on a status alone. `fake` is the provider Platform's Dave calls.
pub fn new_user_journey(t: &Target, fake: &FakeProvider) {
    // (a) A new user claims an agent address.
    let user = claim(t);

    // (b) The billing decision, and the ledger that shows it.
    let billing_url = decide(t, &user);

    // (c) A Dave conversation. The first reply needs admission, so it answers 402 until the person pays.
    let conv = t.call(
        "POST",
        "/v1/conversations",
        Some(&user.token),
        Some(&json!({ "mode": "onboarding" })),
    );
    assert_eq!(conv.status, 201, "{}", conv.text());
    let conv = conv.json();
    let conversation = conv["conversation_id"].as_str().unwrap().to_string();
    assert_eq!(conv["skill"], "onboarding.remote");
    let messages = format!("/v1/conversations/{conversation}/messages");
    let hello = "Hello Dave. I want to get my project onto Superfield.";
    let owed = t.call(
        "POST",
        &messages,
        Some(&user.token),
        Some(&json!({ "text": hello })),
    );
    assert_eq!(owed.status, 402, "{}", owed.text());
    assert_eq!(owed.json()["error"], "payment_required");
    assert_eq!(fake.count(), 0, "no model call before admission");
    assert_eq!(
        usage_rows(t, &user).len(),
        0,
        "no reply was billed before admission"
    );

    pay(t, &user, &billing_url);

    // The reply is metered: one usage row, with the provider, model ID, tokens, and amount.
    fake.push(
        200,
        completion(
            "Welcome. Tell me about the project first.",
            Value::Null,
            120,
            30,
        ),
    );
    let reply = t.call(
        "POST",
        &messages,
        Some(&user.token),
        Some(&json!({ "text": hello })),
    );
    assert_eq!(reply.status, 201, "{}", reply.text());
    assert_eq!(reply.json()["usage"]["model_id"], DAVE_MODEL);
    assert_eq!(fake.count(), 1, "one model call for one reply");
    let rows = usage_rows(t, &user);
    assert_eq!(rows.len(), 1, "one reply, one usage row: {rows:?}");
    assert_eq!(
        rows[0],
        [
            Some(DAVE_PROVIDER.to_string()),
            Some(DAVE_MODEL.to_string()),
            Some("120".to_string()),
            Some("30".to_string()),
            Some("100".to_string()),
            Some(user.agent_id.clone()),
            Some("dave".to_string()),
            Some("reply".to_string()),
        ]
    );
    let ledger = billing_ledger(t, &user);
    assert_eq!(
        ledger["prepaid_balance_minor"], 150,
        "2.50 paid less one 1.00 reply"
    );
    assert_eq!(ledger["owed_minor"], 0);

    // (d) The first push: the agent creates a repository and pushes over git.
    t.create_repo(&user.token, &user.tenant, "app");
    let repo_rows = t
        .db()
        .connect()
        .query(
            "select count(*)::text from repos where owner = $1 and name = 'app'",
            &[Some(user.tenant.as_str())],
        )
        .unwrap()
        .rows;
    assert_eq!(
        repo_rows[0][0].as_deref(),
        Some("1"),
        "the repository row exists"
    );

    let work = Dir::new("journey-work");
    let git = |args: &[&str]| git_ok_at(t.ca.as_deref(), None, &work.0, args);
    git(&["init", "-q", "-b", "main"]);
    write_file(
        &work.0.join("README.md"),
        "A small service that greets people politely.\n",
    );
    git(&["add", "README.md"]);
    git(&["commit", "-qm", "first"]);
    t.git_ok(
        Some(&user.token),
        &work.0,
        &["push", "-q", &t.git_url(&user.tenant, "app"), "HEAD:main"],
    );

    // The push is audited: one git.push row, allowed, with the outcome succeeded, on the repository.
    let repo = format!("{}/app", user.tenant);
    let audit = t
        .db()
        .connect()
        .query(
            "select action, resource_type, resource_id, result, actor_kind, detail->>'outcome'
             from audit_log
             where action = 'git.push' and resource_type = 'git_repository' and resource_id = $1
               and at is not null
             order by id",
            &[Some(repo.as_str())],
        )
        .unwrap()
        .rows;
    assert_eq!(audit.len(), 1, "one push, one git.push row: {audit:?}");
    assert_eq!(
        audit[0],
        [
            Some("git.push".to_string()),
            Some("git_repository".to_string()),
            Some(repo.clone()),
            Some("allowed".to_string()),
            Some("agent".to_string()),
            Some("succeeded".to_string()),
        ]
    );
}

/// The usage rows of `user`'s tenant: provider, model ID, input and output tokens, amount, agent, service, unit.
fn usage_rows(t: &Target, user: &NewUser) -> Vec<[Option<String>; 8]> {
    t.db()
        .connect()
        .query(
            "select provider, model_id, input_tokens::text, output_tokens::text, amount_minor::text,
                    agent_id, service, unit
             from usage_ledger where tenant_id = $1 order by recorded_at, idempotency_key",
            &[Some(user.tenant.as_str())],
        )
        .unwrap()
        .rows
        .into_iter()
        .map(|r| r.try_into().unwrap())
        .collect()
}
