//! `sf eligibility` and `sf accept-advance` end to end (`platform/docs/billing.md`, "Anti-Sybil policy,
//! version 1"). Real Postgres, the real Platform binary, real `sf` with a real `ccsd` that holds both the agent
//! key and the separate development-device key, and a browser simulated in Rust the way WebCrypto signs.

mod common;

use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use common::browser::{Browser, Reply};
use common::ccsd::Ccsd;
use melt_cred::ccsd::{CcsdClient, SIGN_DOMAIN};
use melt_runtime::testpg::{TestPg, USER};
use serde_json::{json, Value};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const DB: &str = "sfcredit";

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
    Command::new(&*std::env::var("CARGO_BIN_EXE_sf").unwrap().leak())
        .args(args)
        .env("SF_CCSD_SOCKET", socket)
        .env("SF_STATE", state)
        .env_remove("XDG_STATE_HOME")
        .env_remove("SF_HARNESS_NAME")
        .env_remove("SF_HARNESS_INSTALLATION_ID")
        .env_remove("SF_HARNESS_VERSION")
        .env_remove("SF_PAYMENT_INSTRUMENT")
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
    String::from_utf8(out.stdout).unwrap()
}

fn call(url: &str, method: &str, token: &str, body: Option<&Value>) -> Reply {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .build();
    let req = agent
        .request(method, url)
        .set("Accept", "application/json")
        .set("Authorization", &format!("Bearer {token}"));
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

fn state_of(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

const HARNESS: [&str; 6] = [
    "--harness-name",
    "codex",
    "--harness-installation",
    "codex-install-0123456789",
    "--harness-version",
    "0.44.0",
];

#[test]
fn sf_signs_with_a_separate_device_key_shows_the_terms_and_accepts_only_on_command() {
    let pg = melt_runtime::testpg::start();
    pg.psql(&format!("create database {DB}")).unwrap();
    assert!(platform(&pg).arg("seed").status().unwrap().success());
    let prices = std::env::temp_dir().join(format!("sf-credit-{}.json", uuid::Uuid::new_v4()));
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
    let data = std::env::temp_dir().join(format!("sf-credit-data-{}", uuid::Uuid::new_v4()));
    let provider = common::provider::Provider::start();
    provider.verify_token("tok-sf-e2e-one", "card-sf-e2e-one");
    let mut api = platform(&pg);
    api.env("PLATFORM_TOKEN", TOKEN)
        .env("PLATFORM_DATA_DIR", &data);
    provider.configure(&mut api);
    let (child, port) = common::spawn_ready(&mut api);
    let _api = Api(child);
    let origin = format!("http://127.0.0.1:{port}");
    let ccsd = Ccsd::start();
    let home = std::env::temp_dir().join(format!("sf-credit-home-{}", uuid::Uuid::new_v4()));
    let one = home.join("one/session.json");
    let ledger_url = format!("{origin}/v1/billing/ledger");

    // Claim: the browser pairs, and sf claims with a CCSD-held agent key.
    let browser = Browser::new();
    let (_, url) = browser.pair(&origin);
    sf_ok(&["pair", &url], &ccsd.socket, &one);
    let token = state_of(&one)["token"].as_str().unwrap().to_string();
    browser
        .prove(&origin)
        .unwrap_or_else(|r| panic!("{} {}", r.status, r.body));
    let agent_key = state_of(&one)["key_id"].as_str().unwrap().to_string();
    let agent_key_id: [u8; 16] = URL_SAFE_NO_PAD
        .decode(&agent_key)
        .unwrap()
        .try_into()
        .unwrap();

    // Defeat run: sign the device challenge with the agent key, as a CLI that skipped the separate device
    // key would. The device signal fails, and the customer is not offered the advance.
    let mut client = CcsdClient::connect(&ccsd.socket, Duration::from_secs(10)).unwrap();
    let agent_info = client.inspect_key(&agent_key_id).unwrap();
    let agent_public = URL_SAFE_NO_PAD.encode(agent_info.public_key);
    let r = call(
        &format!("{origin}/v1/billing/eligibility/challenges"),
        "POST",
        &token,
        Some(&json!({ "public_key": agent_public })),
    );
    assert_eq!(r.status, 201, "{}", r.body);
    let doc = r.json();
    let message = URL_SAFE_NO_PAD
        .decode(doc["message"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        URL_SAFE_NO_PAD
            .decode(doc["signature"]["domain"].as_str().unwrap())
            .unwrap(),
        SIGN_DOMAIN
    );
    let sig = client.sign(&agent_key_id, &message).unwrap();
    let r = call(
        &format!("{origin}/v1/billing/eligibility"),
        "POST",
        &token,
        Some(&json!({
            "device": {
                "challenge_id": doc["challenge_id"],
                "public_key": agent_public,
                "signature": URL_SAFE_NO_PAD.encode(sig),
            },
            "harness": { "name": "codex", "installation_id": "codex-defeat-run-01", "version": "0.44.0" },
        })),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let d = r.json();
    assert_eq!(d["signals"]["device"]["status"], "invalid", "{d}");
    assert_eq!(d["eligible"], false);

    // Nothing to accept before sf has asked for a decision, and the ledger shows no advance.
    let out = sf(&["accept-advance"], &ccsd.socket, &one);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("sf eligibility"));

    // Without a verified payment instrument sf is told it pays as it goes, however good the other signals.
    let mut args = vec!["eligibility"];
    args.extend(HARNESS);
    let shown = sf_ok(&args, &ccsd.socket, &one);
    assert!(shown.starts_with("not eligible: score 3 of 4"), "{shown}");
    assert!(shown.contains("payment_instrument missing"), "{shown}");

    // sf asks for the decision with its own device key and the instrument token. It shows the terms and
    // accepts nothing.
    let mut args = vec!["eligibility"];
    args.extend(HARNESS);
    args.extend(["--payment-instrument", "tok-sf-e2e-one"]);
    let shown = sf_ok(&args, &ccsd.socket, &one);
    assert!(shown.starts_with("eligible: score 4 of 4"), "{shown}");
    assert!(shown.contains("advance of up to 10.00 USD"), "{shown}");
    assert!(shown.contains("advance-terms-v1"), "{shown}");
    assert!(shown.contains("repayable advance"), "{shown}");
    assert!(shown.contains("Nothing is accepted yet"), "{shown}");
    let st = state_of(&one);
    assert_ne!(st["device_key_id"], st["key_id"], "{st}");
    assert!(st["device_key_id"].is_string());
    let l = call(&ledger_url, "GET", &token, None).json();
    assert_eq!(l["advance"]["status"], "none", "{l}");
    assert_eq!(l["decision"]["eligible"], true);

    // An amount above the offer is refused by sf, still without accepting.
    let out = sf(&["accept-advance", "--amount", "10.01"], &ccsd.socket, &one);
    assert_eq!(out.status.code(), Some(2));
    let l = call(&ledger_url, "GET", &token, None).json();
    assert_eq!(l["advance"]["status"], "none");

    // The explicit command takes the advance, and the ledger shows it.
    let done = sf_ok(&["accept-advance", "--amount", "10.00"], &ccsd.socket, &one);
    assert!(
        done.starts_with("advance open: 10.00 USD granted"),
        "{done}"
    );
    let l = call(&ledger_url, "GET", &token, None).json();
    assert_eq!(
        (
            &l["advance"]["status"],
            &l["advance"]["granted_minor"],
            &l["advance"]["remaining_minor"]
        ),
        (&json!("open"), &json!(1000), &json!(1000)),
        "{l}"
    );

    // A second identity on the same device (same device key, same harness) gets the billing page.
    let device_key = st["device_key_id"].as_str().unwrap().to_string();
    let two = home.join("two/session.json");
    let other = Browser::new();
    let (_, url) = other.pair(&origin);
    sf_ok(&["pair", &url], &ccsd.socket, &two);
    other.prove(&origin).unwrap();
    let mut doc = state_of(&two);
    doc["device_key_id"] = device_key.into();
    std::fs::write(&two, doc.to_string()).unwrap();
    let mut args = vec!["eligibility"];
    args.extend(HARNESS);
    args.extend(["--payment-instrument", "tok-sf-e2e-one"]);
    let shown = sf_ok(&args, &ccsd.socket, &two);
    assert!(shown.starts_with("not eligible: score 1 of 4"), "{shown}");
    assert!(shown.contains("device reused"), "{shown}");
    assert!(shown.contains("payment_instrument reused"), "{shown}");
    assert!(shown.contains(&format!("{origin}/billing/")), "{shown}");
    let out = sf(&["accept-advance"], &ccsd.socket, &two);
    assert_eq!(out.status.code(), Some(1));

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&data);
}
