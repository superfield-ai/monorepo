//! Who may open a billing page: only the browser whose installation key registered the pairing address
//! the principal's agent holds now, after proving possession of that key (`platform/docs/onboarding.md`,
//! "Browser roles"). Real Postgres, the real binary, real `sf` with a real `ccsd`, and browsers simulated
//! in Rust the way WebCrypto signs. Test prices only.

mod common;

use std::io::Write;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};

use common::browser::{call, call_with, Browser};
use common::ccsd::Ccsd;
use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, USER};
use serde_json::Value;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const DB: &str = "access";
const LINK_X: &str = "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";
const LINK_Y: &str = "yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy";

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

fn sf(args: &[&str], socket: &Path, state: &Path) -> Output {
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_sf").unwrap().leak())
        .args(args)
        .env("SF_CCSD_SOCKET", socket)
        .env("SF_STATE", state)
        .env_remove("XDG_STATE_HOME")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "sf {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn agent_of(state: &Path) -> String {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(state).unwrap()).unwrap();
    doc["agent_id"].as_str().unwrap().to_string()
}

/// A refusal shows nothing about the principal: no amount, no currency, no agent.
fn reveals_nothing(body: &str, agent: &str) {
    for secret in ["15.01", "USD", "owed_minor", agent] {
        assert!(!body.contains(secret), "{secret:?} leaked: {body}");
    }
}

#[test]
fn only_the_paired_browser_with_a_proven_key_opens_the_billing_page() {
    let pg = melt_runtime::testpg::start();
    pg.psql(&format!("create database {DB}")).unwrap();
    assert!(platform(&pg).arg("seed").status().unwrap().success());
    let prices =
        std::env::temp_dir().join(format!("platform-access-{}.json", uuid::Uuid::new_v4()));
    std::fs::write(
        &prices,
        r#"{"version":1,"currency":"USD","prices":[{"service":"dave","unit":"reply","unit_price_minor":1501}]}"#,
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
    let data = std::env::temp_dir().join(format!("platform-access-data-{}", uuid::Uuid::new_v4()));
    let (child, port) = common::spawn_ready(
        platform(&pg)
            .env("PLATFORM_TOKEN", TOKEN)
            .env("PLATFORM_DATA_DIR", &data),
    );
    let _api = Api(child);
    let origin = format!("http://127.0.0.1:{port}");
    let ccsd = Ccsd::start();
    let home = std::env::temp_dir().join(format!("platform-access-home-{}", uuid::Uuid::new_v4()));
    let (state_x, state_y) = (home.join("x/session.json"), home.join("y/session.json"));

    // Two principals, each paired through its own browser.
    let (a, c) = (Browser::new(), Browser::new());
    let (_, url_a) = a.pair(&origin);
    let (_, url_c) = c.pair(&origin);
    sf(&["pair", &url_a], &ccsd.socket, &state_x);
    sf(&["pair", &url_c], &ccsd.socket, &state_y);
    let (x, y) = (agent_of(&state_x), agent_of(&state_y));

    // X owes for one reply. Each principal has a billing page.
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
    db.batch_execute(&format!(
        "insert into usage_ledger (idempotency_key, tenant_id, service, unit, quantity, price_version,
             unit_price_minor, amount_minor, currency)
         values ('reply-1', '{x}', 'dave', 'reply', 1, 1, 1501, 1501, 'USD');
         insert into billing_links (billing_id, tenant_id) values ('{LINK_X}', '{x}'), ('{LINK_Y}', '{y}')"
    ))
    .unwrap();
    let page_x = format!("{origin}/billing/{LINK_X}");
    let checkout_x = format!("{page_x}/checkout");
    let prepaid = serde_json::json!({ "prepaid_minor": 500 });
    // These rows are keyed by agent, as before billing was keyed by tenant; reads count them as the tenant's.
    let tenant_x = db
        .query(
            "select tenant_id::text from agents where agent_id::text = $1",
            &[Some(&x)],
        )
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();

    // Only the link: refused, and nothing is shown.
    let r = call(&page_x, "GET", None, None);
    assert_eq!(r.status, 401);
    reveals_nothing(&r.body, &x);
    assert!(
        r.body.contains("/v1/browser-sessions"),
        "the page can prove the browser"
    );
    let r = call(&checkout_x, "POST", None, Some(&prepaid));
    assert_eq!(r.status, 401);
    reveals_nothing(&r.body, &x);

    // The paired browser proves possession and gets a short-lived, script-proof cookie.
    let (r, challenge) = a.challenge(&origin);
    assert_eq!(
        r.json()["signature"]["covers"],
        "the decoded message, with no domain prefix"
    );
    let (id, message) = challenge.unwrap();
    let text = String::from_utf8_lossy(&message);
    assert!(
        text.contains("superfield-browser-session\norigin=")
            && text.contains("\nprotocol=1\naddress=")
    );
    // WebCrypto may hand back a high-S signature: refused, and the challenge is not spent.
    let high = a.submit(&origin, &id, &a.sign_high_s(&message));
    assert_eq!(high.status, 401, "{}", high.body);
    assert!(high.cookie.is_none());
    let low = a.submit(&origin, &id, &a.sign_low_s(&message));
    assert_eq!(low.status, 201, "{}", low.body);
    assert_eq!(
        low.json()["roles"],
        serde_json::json!([format!("billing:{tenant_x}")])
    );
    let set = low.cookie.unwrap();
    for attr in [
        "sf_browser=",
        "HttpOnly",
        "SameSite=Strict",
        "Path=/",
        "Max-Age=",
    ] {
        assert!(set.contains(attr), "{attr} missing: {set}");
    }
    assert!(!set.contains("Secure"), "plain http on loopback: {set}");
    let cookie_a = set.split(';').next().unwrap().to_string();
    // A used challenge does not work twice.
    assert_eq!(a.submit(&origin, &id, &a.sign_low_s(&message)).status, 401);

    // With the cookie the page shows what is owed, and checkout starts.
    let r = call(&page_x, "GET", Some(&cookie_a), None);
    assert_eq!(r.status, 200);
    assert!(r.body.contains("15.01 USD"), "{}", r.body);
    assert!(!r.body.contains(&x), "the page names no principal");
    let r = call(&checkout_x, "POST", Some(&cookie_a), Some(&prepaid));
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["amount_minor"], 2001);

    // A page on another origin cannot borrow the cookie. `SameSite=Strict` lets a sibling subdomain through, so the
    // edge's `origin_check` refuses it before any handler runs, and no checkout reaches the worker.
    let host = origin.trim_start_matches("http://");
    let sibling = format!("http://evil.{host}");
    for headers in [
        vec![("Origin", "https://evil.example.test")],
        vec![("Origin", sibling.as_str())],
        vec![("Sec-Fetch-Site", "same-site")],
        vec![("Sec-Fetch-Site", "cross-site")],
    ] {
        let r = call_with(
            &checkout_x,
            "POST",
            Some(&cookie_a),
            &headers,
            Some(&prepaid),
        );
        assert_eq!(r.status, 403, "{headers:?}: {}", r.body);
        assert_eq!(r.json()["error"], "forbidden", "{headers:?}");
        assert!(
            !r.body.contains("amount_minor"),
            "{headers:?}: reached the worker"
        );
    }
    // The billing page's own fetch sends these headers, and gets the worker's answer.
    let r = call_with(
        &checkout_x,
        "POST",
        Some(&cookie_a),
        &[
            ("Origin", origin.as_str()),
            ("Sec-Fetch-Site", "same-origin"),
        ],
        Some(&prepaid),
    );
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.json()["amount_minor"], 2001);

    // Another principal's paired browser holds no role here.
    let cookie_c = c
        .prove(&origin)
        .unwrap_or_else(|r| panic!("{} {}", r.status, r.body));
    let r = call(&page_x, "GET", Some(&cookie_c), None);
    assert_eq!(r.status, 403);
    reveals_nothing(&r.body, &x);
    assert_eq!(
        call(&checkout_x, "POST", Some(&cookie_c), Some(&prepaid)).status,
        403
    );
    assert_eq!(
        call(
            &format!("{origin}/billing/{LINK_Y}"),
            "GET",
            Some(&cookie_c),
            None
        )
        .status,
        200
    );

    // A browser that registered but was never claimed gets no role and no cookie; an unknown one, no challenge.
    let d = Browser::new();
    d.pair(&origin);
    let refused = d.prove(&origin).unwrap_err();
    assert_eq!(refused.status, 403);
    assert!(refused.cookie.is_none());
    assert_eq!(Browser::new().prove(&origin).unwrap_err().status, 404);

    // A tampered cookie, and an agent's own session token as a cookie, are not browser sessions.
    let mut forged = cookie_a.clone().into_bytes();
    let last = forged.len() - 5;
    forged[last] = if forged[last] == b'A' { b'B' } else { b'A' };
    let forged = String::from_utf8(forged).unwrap();
    assert_eq!(call(&page_x, "GET", Some(&forged), None).status, 401);
    let agent_token: Value =
        serde_json::from_str(&std::fs::read_to_string(&state_x).unwrap()).unwrap();
    let as_cookie = format!("sf_browser={}", agent_token["token"].as_str().unwrap());
    assert_eq!(call(&page_x, "GET", Some(&as_cookie), None).status, 401);

    // Browser A is lost. Recovery moves X to browser B, and the billing role with it, at once.
    let b = Browser::new();
    let (_, url_b) = b.pair(&origin);
    sf(&["recover", &url_b], &ccsd.socket, &state_x);
    let r = call(&page_x, "GET", Some(&cookie_a), None);
    assert_eq!(r.status, 403, "A's unexpired cookie stops working at once");
    reveals_nothing(&r.body, &x);
    assert_eq!(
        call(&checkout_x, "POST", Some(&cookie_a), Some(&prepaid)).status,
        403
    );
    assert_eq!(
        a.prove(&origin).unwrap_err().status,
        410,
        "a revoked browser gets no challenge"
    );
    let cookie_b = b
        .prove(&origin)
        .unwrap_or_else(|r| panic!("{} {}", r.status, r.body));
    let r = call(&page_x, "GET", Some(&cookie_b), None);
    assert_eq!(r.status, 200);
    assert!(r.body.contains("15.01 USD"));

    // A 402 body tells the agent what to hand its person.
    let body = serde_json::json!({
        "error": "payment_required",
        "amount_owed": { "minor": 1001, "currency": "USD" },
        "billing_url": page_x,
    });
    let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_sf").unwrap().leak())
        .arg("billing")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(body.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let line = String::from_utf8_lossy(&out.stdout);
    assert!(
        line.contains("10.01 USD is owed") && line.contains(&page_x),
        "{line}"
    );
    assert!(line.contains("the browser they paired with"), "{line}");

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn every_agent_in_a_tenant_opens_the_tenants_one_billing_page() {
    let pg = melt_runtime::testpg::start();
    pg.psql(&format!("create database {DB}")).unwrap();
    assert!(platform(&pg).arg("seed").status().unwrap().success());
    let prices =
        std::env::temp_dir().join(format!("platform-access-{}.json", uuid::Uuid::new_v4()));
    std::fs::write(
        &prices,
        r#"{"version":1,"currency":"USD","prices":[{"service":"dave","unit":"reply","unit_price_minor":1501}]}"#,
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
    let data = std::env::temp_dir().join(format!("platform-access-data-{}", uuid::Uuid::new_v4()));
    let (child, port) = common::spawn_ready(
        platform(&pg)
            .env("PLATFORM_TOKEN", TOKEN)
            .env("PLATFORM_DATA_DIR", &data),
    );
    let _api = Api(child);
    let origin = format!("http://127.0.0.1:{port}");
    let ccsd = Ccsd::start();
    let home = std::env::temp_dir().join(format!("platform-access-home-{}", uuid::Uuid::new_v4()));
    let (state_1, state_2) = (home.join("1/session.json"), home.join("2/session.json"));

    // Two agents, each paired through its own browser. Each claim made its own tenant.
    let (b1, b2, stranger) = (Browser::new(), Browser::new(), Browser::new());
    let (_, url_1) = b1.pair(&origin);
    let (_, url_2) = b2.pair(&origin);
    let (_, url_s) = stranger.pair(&origin);
    sf(&["pair", &url_1], &ccsd.socket, &state_1);
    sf(&["pair", &url_2], &ccsd.socket, &state_2);
    sf(
        &["pair", &url_s],
        &ccsd.socket,
        &home.join("s/session.json"),
    );
    let (a1, a2) = (agent_of(&state_1), agent_of(&state_2));

    // No product path adds a second agent to a tenant yet, so the test moves agent 2 into agent 1's.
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
            &[Some(&a1)],
        )
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    db.batch_execute(&format!(
        "update agents set tenant_id = '{tenant}' where agent_id = '{a2}';
         insert into usage_ledger (idempotency_key, tenant_id, agent_id, service, unit, quantity,
             price_version, unit_price_minor, amount_minor, currency)
         values ('reply-1', '{tenant}', '{a1}', 'dave', 'reply', 1, 1, 1001, 1001, 'USD'),
                ('reply-2', '{tenant}', '{a2}', 'dave', 'reply', 1, 1, 500, 500, 'USD');
         insert into billing_links (billing_id, tenant_id) values ('{LINK_X}', '{tenant}')"
    ))
    .unwrap();
    let page = format!("{origin}/billing/{LINK_X}");

    // Both agents' paired browsers hold the tenant's billing role and see one bill: 10.01 + 5.00.
    for b in [&b1, &b2] {
        let cookie = b
            .prove(&origin)
            .unwrap_or_else(|r| panic!("{} {}", r.status, r.body));
        let r = call(&page, "GET", Some(&cookie), None);
        assert_eq!(r.status, 200, "{}", r.body);
        assert!(r.body.contains("15.01 USD"), "{}", r.body);
    }
    // A browser of another tenant's agent does not.
    let cookie = stranger.prove(&origin).unwrap();
    let r = call(&page, "GET", Some(&cookie), None);
    assert_eq!(r.status, 403);
    reveals_nothing(&r.body, &tenant);

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&data);
}
