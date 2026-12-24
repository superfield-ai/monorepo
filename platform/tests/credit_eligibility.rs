//! The anti-Sybil decision and the advance over HTTP (`platform/docs/billing.md`, "Anti-Sybil policy,
//! version 1"). Real Postgres, the real binary, real `sf` with a real `ccsd`, a browser simulated in Rust the
//! way WebCrypto signs, and a development-device key signed the way CCSD signs. Test prices only.

mod common;

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use common::browser::{Browser, Reply};
use common::ccsd::Ccsd;
use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, USER};
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use serde_json::{json, Value};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const DB: &str = "credit";

fn platform(pg: &TestPg) -> Command {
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

struct Api(Child);

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Pair through `sf` with a key in `ccsd`, and return the agent ID and its session token.
fn sf_pair(url: &str, socket: &Path, state: &Path) -> (String, String) {
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_sf").unwrap().leak())
        .args(["pair", url])
        .env("SF_CCSD_SOCKET", socket)
        .env("SF_STATE", state)
        .env_remove("XDG_STATE_HOME")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "sf pair: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(state).unwrap()).unwrap();
    (
        doc["agent_id"].as_str().unwrap().into(),
        doc["token"].as_str().unwrap().into(),
    )
}

/// One call as an agent, with its bearer token.
fn agent_call(url: &str, method: &str, token: Option<&str>, body: Option<&Value>) -> Reply {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .build();
    let mut req = agent.request(method, url).set("Accept", "application/json");
    if let Some(t) = token {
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
    Reply {
        status: res.status(),
        cookie: None,
        body: res.into_string().unwrap(),
    }
}

/// A development-device key, held apart from every agent key.
struct Device(SigningKey);

impl Device {
    fn new() -> Device {
        Device(melt_auth::token::generate_signing_key().unwrap())
    }

    fn public(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.0.verifying_key().to_sec1_point(false).as_bytes())
    }

    /// Ask for a device challenge and sign it as CCSD signs: the domain the answer names, then the message.
    fn proof(&self, origin: &str, token: &str) -> Value {
        let r = agent_call(
            &format!("{origin}/v1/billing/eligibility/challenges"),
            "POST",
            Some(token),
            Some(&json!({ "public_key": self.public() })),
        );
        assert_eq!(r.status, 201, "{}", r.body);
        let doc = r.json();
        let decode = |v: &Value| URL_SAFE_NO_PAD.decode(v.as_str().unwrap()).unwrap();
        let message = decode(&doc["message"]);
        assert!(String::from_utf8_lossy(&message).contains("superfield-device\norigin="));
        let mut signed = decode(&doc["signature"]["domain"]);
        signed.extend_from_slice(&message);
        let sig: Signature = self.0.sign(&signed);
        json!({
            "challenge_id": doc["challenge_id"],
            "public_key": self.public(),
            "signature": URL_SAFE_NO_PAD.encode(sig.normalize_s().to_bytes()),
        })
    }
}

/// An instrument token the fixture provider verifies as `card`.
fn instrument(provider: &common::provider::Provider, card: &str) -> Value {
    let token = format!("tok-{}", uuid::Uuid::new_v4().simple());
    provider.verify_token(&token, card);
    json!({ "token": token })
}

fn harness() -> Value {
    json!({ "name": "codex", "installation_id": "codex-install-0123456789", "version": "0.44.0" })
}

#[test]
fn an_eligible_agent_takes_the_advance_and_a_second_identity_from_the_same_signals_does_not() {
    let pg = melt_runtime::testpg::start();
    pg.psql(&format!("create database {DB}")).unwrap();
    assert!(platform(&pg).arg("seed").status().unwrap().success());
    let prices =
        std::env::temp_dir().join(format!("platform-credit-{}.json", uuid::Uuid::new_v4()));
    std::fs::write(
        &prices,
        r#"{"version":1,"currency":"USD","prices":[{"service":"dave","unit":"reply","unit_price_minor":600}]}"#,
    )
    .unwrap();
    assert!(platform(&pg)
        .arg("prices")
        .arg("load")
        .arg(&prices)
        .status()
        .unwrap()
        .success());
    let _ = std::fs::remove_file(&prices);
    let data = std::env::temp_dir().join(format!("platform-credit-data-{}", uuid::Uuid::new_v4()));
    let provider = common::provider::Provider::start();
    let mut api = platform(&pg);
    api.env("PLATFORM_TOKEN", TOKEN)
        .env("PLATFORM_DATA_DIR", &data);
    provider.configure(&mut api);
    let (child, port) = common::spawn_ready(&mut api);
    let _api = Api(child);
    let origin = format!("http://127.0.0.1:{port}");
    let ccsd = Ccsd::start();
    let home = std::env::temp_dir().join(format!("platform-credit-home-{}", uuid::Uuid::new_v4()));
    let decide_url = format!("{origin}/v1/billing/eligibility");
    let accept_url = format!("{origin}/v1/billing/advance");
    let ledger_url = format!("{origin}/v1/billing/ledger");

    // The first customer claims through its browser with a CCSD-held agent key.
    let browser = Browser::new();
    let (_, url) = browser.pair(&origin);
    let (agent, token) = sf_pair(&url, &ccsd.socket, &home.join("one/session.json"));
    let device = Device::new();

    // Every route needs an agent session.
    assert_eq!(
        agent_call(&decide_url, "POST", None, Some(&json!({}))).status,
        401
    );
    assert_eq!(agent_call(&ledger_url, "GET", None, None).status, 401);

    // Before the browser proves its key, the browser signal is missing and the customer pays as it goes.
    let r = agent_call(
        &decide_url,
        "POST",
        Some(&token),
        Some(&json!({
            "device": device.proof(&origin, &token),
            "harness": harness(),
            "instrument": instrument(&provider, "card-e2e-one"),
        })),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let d = r.json();
    assert_eq!(
        (&d["version"], &d["score"], &d["threshold"], &d["eligible"]),
        (&json!("sybil-v2"), &json!(3), &json!(4), &json!(false)),
        "{d}"
    );
    assert_eq!(d["signals"]["browser"]["status"], "missing");
    assert!(d.get("offer").is_none());
    assert!(d["checkout"]["billing_url"]
        .as_str()
        .unwrap()
        .starts_with(&format!("{origin}/billing/")));
    let refused = agent_call(
        &accept_url,
        "POST",
        Some(&token),
        Some(&json!({
            "decision_id": d["decision_id"], "accept": true, "amount_minor": 1000,
            "terms_version": "advance-terms-v1",
        })),
    );
    assert_eq!(refused.status, 403, "{}", refused.body);

    // The paired browser proves possession, but no instrument is presented: three of four is no offer, so
    // the three signals that cost nothing to forge are not enough.
    browser
        .prove(&origin)
        .unwrap_or_else(|r| panic!("{} {}", r.status, r.body));
    let r = agent_call(
        &decide_url,
        "POST",
        Some(&token),
        Some(&json!({ "device": device.proof(&origin, &token), "harness": harness() })),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let d = r.json();
    assert_eq!((&d["score"], &d["eligible"]), (&json!(3), &json!(false)));
    assert_eq!(d["signals"]["payment_instrument"]["status"], "missing");
    assert!(d.get("offer").is_none());
    // A token the provider never verified is refused as invalid.
    let r = agent_call(
        &decide_url,
        "POST",
        Some(&token),
        Some(&json!({
            "device": device.proof(&origin, &token),
            "harness": harness(),
            "instrument": { "token": "tok-made-up" },
        })),
    );
    let d = r.json();
    assert_eq!(
        d["signals"]["payment_instrument"]["status"], "invalid",
        "{d}"
    );
    assert_eq!(d["eligible"], false);

    // With an instrument the provider verified, all four signals pass and the offer names its terms.
    let r = agent_call(
        &decide_url,
        "POST",
        Some(&token),
        Some(&json!({
            "device": device.proof(&origin, &token),
            "harness": harness(),
            "instrument": instrument(&provider, "card-e2e-one"),
        })),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let d = r.json();
    assert_eq!((&d["score"], &d["eligible"]), (&json!(4), &json!(true)));
    for kind in ["browser", "device", "harness", "payment_instrument"] {
        assert_eq!(d["signals"][kind]["status"], "pass", "{kind}: {d}");
    }
    assert_eq!(d["signals"]["harness"]["trust"], "reported");
    let offer = &d["offer"];
    assert_eq!(
        (&offer["amount_minor"], &offer["currency"]),
        (&json!(1000), &json!("USD"))
    );
    assert_eq!(offer["accept_url"], accept_url.as_str());
    assert!(!offer["terms"].as_array().unwrap().is_empty());

    // Explicit acceptance extends the advance up front. A replay changes nothing.
    let acceptance = json!({
        "decision_id": d["decision_id"], "accept": true, "amount_minor": 1000,
        "terms_version": offer["terms_version"],
    });
    let r = agent_call(&accept_url, "POST", Some(&token), Some(&acceptance));
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["advance"]["status"], "open");
    assert_eq!(
        agent_call(&accept_url, "POST", Some(&token), Some(&acceptance)).status,
        200
    );

    // The customer uses 6.00 of it. The ledger shows the advance, its use, what is owed, and the balance.
    let mut db = Connection::connect(&ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: Redacted::new(pg.password.clone()),
        database: DB.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    })
    .unwrap();
    let tenant = db
        .query(
            "select tenant_id::text from agents where agent_id::text = $1",
            &[Some(&agent)],
        )
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    db.batch_execute(&format!(
        "insert into usage_ledger (idempotency_key, tenant_id, agent_id, service, unit, quantity,
             price_version, unit_price_minor, amount_minor, currency)
         values ('reply-1', '{tenant}', '{agent}', 'dave', 'reply', 1, 1, 600, 600, 'USD')"
    ))
    .unwrap();
    let r = agent_call(&ledger_url, "GET", Some(&token), None);
    assert_eq!(r.status, 200, "{}", r.body);
    let l = r.json();
    assert_eq!(
        (
            &l["advance"]["granted_minor"],
            &l["advance"]["used_minor"],
            &l["advance"]["remaining_minor"],
            &l["owed_minor"],
            &l["prepaid_balance_minor"],
        ),
        (
            &json!(1000),
            &json!(600),
            &json!(400),
            &json!(600),
            &json!(0)
        )
    );
    assert_eq!(l["decision"]["version"], "sybil-v2");

    // The same actor makes a second identity: a new browser, a new CCSD agent key, the same device and
    // harness. It is refused credit and routed to pay-as-you-go checkout.
    let other = Browser::new();
    let (_, url) = other.pair(&origin);
    let (_, token_2) = sf_pair(&url, &ccsd.socket, &home.join("two/session.json"));
    other.prove(&origin).unwrap();
    let r = agent_call(
        &decide_url,
        "POST",
        Some(&token_2),
        Some(&json!({
            "device": device.proof(&origin, &token_2),
            "harness": harness(),
            "instrument": instrument(&provider, "card-e2e-one"),
        })),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let d2 = r.json();
    assert_eq!(d2["signals"]["browser"]["status"], "pass");
    assert_eq!(d2["signals"]["payment_instrument"]["status"], "reused");
    assert_eq!(d2["signals"]["device"]["status"], "reused");
    assert_eq!(d2["signals"]["harness"]["status"], "reused");
    assert_eq!(d2["eligible"], false);
    assert!(d2.get("offer").is_none());
    let checkout = d2["checkout"]["billing_url"].as_str().unwrap();
    assert!(checkout.starts_with(&format!("{origin}/billing/")));
    let r = agent_call(
        &accept_url,
        "POST",
        Some(&token_2),
        Some(&json!({
            "decision_id": d2["decision_id"], "accept": true, "amount_minor": 1000,
            "terms_version": "advance-terms-v1",
        })),
    );
    assert_eq!(r.status, 403, "{}", r.body);
    let l2 = agent_call(&ledger_url, "GET", Some(&token_2), None).json();
    assert_eq!(l2["advance"]["status"], "none");

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&data);
}
