//! The billing page and the mock payment provider over HTTP, against a real Postgres and the real binary.
//! A principal owes for one reply; the person opens the billing page, pays what is owed plus a new
//! prepaid balance in one payment, and the provider's signed notice is applied once. The person's browser
//! proves possession of its installation key first, as the billing page needs. Test prices only.

mod common;

use std::process::{Child, Command, Stdio};

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, USER};
use serde_json::Value;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const DB: &str = "checkout";
const LINK: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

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

fn call(url: &str, method: &str, body: Option<&str>) -> (u16, String) {
    call_as(url, method, None, body)
}

fn call_as(url: &str, method: &str, cookie: Option<&str>, body: Option<&str>) -> (u16, String) {
    let mut req = ureq::request(method, url).set("Accept", "application/json");
    if let Some(c) = cookie {
        req = req.set("Cookie", c);
    }
    let res = match body {
        Some(b) => req.set("Content-Type", "application/json").send_string(b),
        None => req.call(),
    };
    let res = match res {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(e) => panic!("{method} {url}: {e}"),
    };
    (res.status(), res.into_string().unwrap())
}

fn json(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("{e}: {text}"))
}

#[test]
fn a_person_pays_what_is_owed_plus_a_prepaid_balance_in_one_payment() {
    let pg = melt_runtime::testpg::start();
    pg.psql(&format!("create database {DB}")).unwrap();
    assert!(platform(&pg).arg("seed").status().unwrap().success());
    let prices =
        std::env::temp_dir().join(format!("platform-checkout-{}.json", uuid::Uuid::new_v4()));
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

    let data =
        std::env::temp_dir().join(format!("platform-checkout-data-{}", uuid::Uuid::new_v4()));
    let (child, port) = common::spawn_ready(
        platform(&pg)
            .env("PLATFORM_TOKEN", TOKEN)
            .env("PLATFORM_DATA_DIR", &data),
    );
    let _api = Api(child);
    let origin = format!("http://127.0.0.1:{port}");

    // The tenant's browser paired, and the tenant's agent holds that address.
    let browser = common::browser::Browser::new();
    let (address, _) = browser.pair(&origin);
    let (agent, tenant) = (
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
    );

    // The principal used one reply it has not paid for, and has a billing page.
    let mut c = Connection::connect(&ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: Redacted::new(pg.password.clone()),
        database: DB.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    })
    .unwrap();
    c.batch_execute(&format!(
        "insert into tenants (tenant_id) values ('{tenant}');
         insert into agents (agent_id, public_key, pairing_address, tenant_id)
             values ('{agent}', 'agent-key', '{address}', '{tenant}');
         insert into usage_ledger (idempotency_key, tenant_id, agent_id, service, unit, quantity,
             price_version, unit_price_minor, amount_minor, currency)
         values ('reply-1', '{tenant}', '{agent}', 'dave', 'reply', 1, 1, 1501, 1501, 'USD');
         insert into billing_links (billing_id, tenant_id) values ('{LINK}', '{tenant}')"
    ))
    .unwrap();
    let cookie = browser
        .prove(&origin)
        .unwrap_or_else(|r| panic!("{} {}", r.status, r.body));

    // The billing page shows what is owed, and holds no credential.
    let (status, page) = call_as(
        &format!("{origin}/billing/{LINK}"),
        "GET",
        Some(&cookie),
        None,
    );
    assert_eq!(status, 200);
    assert!(page.contains("15.01 USD"), "{page}");
    assert!(page.contains("no subscription"));
    assert!(
        !page.contains(&agent)
            && !page.contains(&tenant)
            && !page.to_ascii_lowercase().contains("token")
    );
    let unknown = "c".repeat(43);
    assert_eq!(
        call_as(
            &format!("{origin}/billing/{unknown}"),
            "GET",
            Some(&cookie),
            None
        )
        .0,
        404
    );

    // A checkout is one amount, paid once.
    let checkout = format!("{origin}/billing/{LINK}/checkout");
    let (status, _) = call_as(
        &checkout,
        "POST",
        Some(&cookie),
        Some(r#"{"prepaid_minor":500,"interval":"month"}"#),
    );
    assert_eq!(status, 400);
    let (status, body) = call_as(
        &checkout,
        "POST",
        Some(&cookie),
        Some(r#"{"prepaid_minor":500}"#),
    );
    assert_eq!(status, 201, "{body}");
    let k = json(&body);
    assert_eq!(
        (&k["owed_minor"], &k["prepaid_minor"], &k["amount_minor"]),
        (&Value::from(1501), &Value::from(500), &Value::from(2001))
    );
    let pay_url = k["pay_url"].as_str().unwrap().to_string();
    assert!(
        pay_url.starts_with(&format!("{origin}/mock-pay/")),
        "{pay_url}"
    );

    // The mock provider's page, then its confirmation step.
    let (status, mock) = call(&pay_url, "GET", None);
    assert_eq!(status, 200);
    assert!(mock.contains("20.01 USD") && mock.contains("No money moves"));
    let (status, paid) = call(&pay_url, "POST", None);
    assert_eq!(status, 200, "{paid}");
    let paid = json(&paid);
    assert_eq!(paid["applied"], "new");
    let notice = paid["notice"].as_str().unwrap().to_string();

    // The provider delivers its notice again: applied once.
    let notify = format!("{origin}/v1/payments/notify");
    let (status, again) = call(&notify, "POST", Some(&notice));
    assert_eq!(status, 200);
    assert_eq!(json(&again)["applied"], "replayed");
    // A tampered notice is refused.
    let mut tampered = notice.clone().into_bytes();
    tampered[5] ^= 1;
    let (status, _) = call(&notify, "POST", Some(&String::from_utf8(tampered).unwrap()));
    assert_eq!(status, 401);

    // Owed 15.01, paid 20.01: the balance is 5.00.
    let balance = c
        .query(
            "select ((select sum(amount_minor) from balance_credits where tenant_id = $1)
                   - (select sum(amount_minor) from usage_ledger where tenant_id = $1))::text",
            &[Some(&tenant)],
        )
        .unwrap();
    assert_eq!(balance.rows[0][0].as_deref(), Some("500"));
    let (_, page) = call_as(
        &format!("{origin}/billing/{LINK}"),
        "GET",
        Some(&cookie),
        None,
    );
    assert!(page.contains("0.00 USD"), "{page}");
    let _ = std::fs::remove_dir_all(&data);
}
