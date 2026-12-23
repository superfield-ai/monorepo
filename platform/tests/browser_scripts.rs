//! The browser scripts, run in a real headless Chromium (`platform/docs/onboarding.md`, sections 1 and 2,
//! "Browser roles"). The bootstrap page makes a non-extractable key, keeps it in IndexedDB, and registers
//! it. The billing page's refused-page script proves possession of that key with WebCrypto, normalizes S,
//! and reloads into the billing page. Real Postgres, the real binary, real `sf` with a real `ccsd`.
//! Without Chromium this test fails; set `CDP_CHROME_BIN` or install Playwright's Chromium.

mod common;

use std::path::Path;
use std::process::{Child, Command, Stdio};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use common::browser::call;
use common::ccsd::Ccsd;
use common::chromium::Chromium;
use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, USER};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const DB: &str = "browserscripts";
const LINK: &str = "sssssssssssssssssssssssssssssssssssssssssss";
/// How many fresh proofs the billing page may need before WebCrypto hands it a high-S signature. Each
/// signature is high-S with probability one half.
const MAX_PROOFS: usize = 40;

/// Counts what WebCrypto returns before the page touches it: how many raw signatures had a high S and
/// how many a low S. It passes every signature through unchanged.
const SIGNATURE_OBSERVER: &str = r#"(function () {
  var N = 0xffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551n;
  var sign = SubtleCrypto.prototype.sign;
  SubtleCrypto.prototype.sign = async function () {
    var sig = await sign.apply(this, arguments);
    var b = new Uint8Array(sig), s = 0n;
    for (var i = 32; i < 64; i++) s = (s << 8n) | BigInt(b[i]);
    var k = s > N / 2n ? "sf-test-high-s" : "sf-test-low-s";
    sessionStorage.setItem(k, String(Number(sessionStorage.getItem(k) || 0) + 1));
    return sig;
  };
})();"#;

/// The installation key the bootstrap page stored: whether its private half is extractable, whether an
/// export of it is refused, and the raw public key.
const STORED_KEY: &str = r#"(async function () {
  var db = await new Promise(function (ok, fail) {
    var r = indexedDB.open("superfield", 1);
    r.onsuccess = function () { ok(r.result); };
    r.onerror = function () { fail(r.error); };
  });
  var pair = await new Promise(function (ok, fail) {
    var g = db.transaction("installation", "readonly").objectStore("installation").get("key");
    g.onsuccess = function () { ok(g.result); };
    g.onerror = function () { fail(g.error); };
  });
  var exported = "exported";
  try { await crypto.subtle.exportKey("pkcs8", pair.privateKey); } catch (e) { exported = e.name; }
  var raw = new Uint8Array(await crypto.subtle.exportKey("raw", pair.publicKey)), s = "";
  for (var i = 0; i < raw.length; i++) s += String.fromCharCode(raw[i]);
  return {
    extractable: pair.privateKey.extractable,
    type: pair.privateKey.type,
    algorithm: pair.privateKey.algorithm.name,
    curve: pair.privateKey.algorithm.namedCurve,
    usages: pair.privateKey.usages,
    export: exported,
    public: btoa(s).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "")
  };
})()"#;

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

fn sf(args: &[&str], socket: &Path, state: &Path) {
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
}

/// Open the bootstrap page from a blank page and return the address its script moved to.
fn bootstrap(browser: &mut Chromium, origin: &str) -> String {
    browser.navigate("about:blank");
    browser.wait_for("a blank page", "location.href === 'about:blank'");
    browser.navigate(&format!("{origin}/"));
    let path = browser.wait_for(
        "the bootstrap page to move to the pairing page",
        "location.protocol === 'http:' && location.pathname.length === 44 && location.pathname",
    );
    let address = path.as_str().unwrap()[1..].to_string();
    assert!(
        address
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "{address}"
    );
    let text = browser.wait_for(
        "the pairing page",
        "document.readyState === 'complete' && document.body.innerText",
    );
    assert!(
        text.as_str().unwrap().contains("No humans allowed"),
        "{text}"
    );
    address
}

/// Open the billing page from a blank page. The refused page's script proves this browser and reloads.
/// Returns what the page settled on: `{"owed": ..}` or `{"refused": ..}`.
fn open_billing(browser: &mut Chromium, url: &str, path: &str) -> Value {
    browser.navigate("about:blank");
    browser.wait_for("a blank page", "location.href === 'about:blank'");
    browser.navigate(url);
    browser.wait_for(
        "the billing page or a refusal",
        &format!(
            r#"(function () {{
  if (location.pathname !== {path:?}) return null;
  var owed = document.getElementById("owed");
  if (owed) return {{ owed: owed.textContent, text: document.body.innerText }};
  var s = document.getElementById("status");
  if (s && document.readyState === "complete"
      && s.textContent !== "Checking that this is the browser you paired with.") return {{ refused: s.textContent }};
  return null;
}})()"#
        ),
    )
}

#[test]
fn the_bootstrap_and_billing_scripts_work_in_a_real_browser() {
    // The browser first, so a host without Chromium fails at once.
    let mut browser = Chromium::launch();
    browser.call("Page.enable", json!({}));
    browser.call(
        "Page.addScriptToEvaluateOnNewDocument",
        json!({ "source": SIGNATURE_OBSERVER }),
    );

    let pg = melt_runtime::testpg::start();
    pg.psql(&format!("create database {DB}")).unwrap();
    assert!(platform(&pg).arg("seed").status().unwrap().success());
    let prices = std::env::temp_dir().join(format!(
        "platform-browser-scripts-{}.json",
        uuid::Uuid::new_v4()
    ));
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
    let data = std::env::temp_dir().join(format!(
        "platform-browser-scripts-data-{}",
        uuid::Uuid::new_v4()
    ));
    let (child, port) = common::spawn_ready(
        platform(&pg)
            .env("PLATFORM_TOKEN", TOKEN)
            .env("PLATFORM_DATA_DIR", &data),
    );
    let _api = Api(child);
    let origin = format!("http://127.0.0.1:{port}");

    // The bootstrap page makes a key, registers it, and lands on the pairing page.
    let address = bootstrap(&mut browser, &origin);
    let key = browser.eval(STORED_KEY);
    assert_eq!(
        key["extractable"], false,
        "the private key is not extractable: {key}"
    );
    assert_eq!(key["type"], "private");
    assert_eq!(key["algorithm"], "ECDSA");
    assert_eq!(key["curve"], "P-256");
    assert_eq!(key["usages"], json!(["sign"]));
    assert_eq!(
        key["export"], "InvalidAccessError",
        "the page cannot export the private key"
    );
    let public = URL_SAFE_NO_PAD
        .decode(key["public"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        URL_SAFE_NO_PAD.encode(Sha256::digest(&public)),
        address,
        "the address is the hash of the stored public key"
    );
    let doc = call(&format!("{origin}/{address}"), "GET", None, None);
    assert_eq!(doc.status, 200, "the address is registered: {}", doc.body);
    assert_eq!(doc.json()["pairing"]["address"], address.as_str());

    // A reload keeps the key in IndexedDB, so the browser keeps its address.
    assert_eq!(
        bootstrap(&mut browser, &origin),
        address,
        "a reload keeps the address"
    );
    assert_eq!(browser.eval(STORED_KEY)["public"], key["public"]);

    // An agent claims the address with the real CLI and a real CCSD key, and owes for one reply.
    let ccsd = Ccsd::start();
    let home = std::env::temp_dir().join(format!(
        "platform-browser-scripts-home-{}",
        uuid::Uuid::new_v4()
    ));
    let state = home.join("session.json");
    sf(
        &["pair", &format!("{origin}/{address}")],
        &ccsd.socket,
        &state,
    );
    let session: Value = serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
    let agent = session["agent_id"].as_str().unwrap().to_string();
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
         values ('reply-1', '{agent}', 'dave', 'reply', 1, 1, 1501, 1501, 'USD');
         insert into billing_links (billing_id, tenant_id) values ('{LINK}', '{agent}')"
    ))
    .unwrap();
    let path = format!("/billing/{LINK}");
    let billing = format!("{origin}{path}");
    assert_eq!(
        call(&billing, "GET", None, None).status,
        401,
        "the link alone opens nothing"
    );

    // The paired browser opens the billing page: its script proves the key and reloads with a session.
    // Each proof starts without a cookie, until WebCrypto has handed the script a high-S signature that it
    // had to normalize.
    let mut proofs = 0;
    let (high, low) = loop {
        proofs += 1;
        if proofs > 1 {
            browser.delete_cookie("sf_browser", &origin);
        }
        assert!(
            browser.cookies(&origin).is_empty(),
            "each proof starts with no cookie"
        );
        let page = open_billing(&mut browser, &billing, &path);
        assert!(
            page.get("refused").is_none(),
            "proof {proofs} was refused: {page}"
        );
        assert_eq!(page["owed"], "15.01 USD", "{page}");
        assert!(!page["text"].as_str().unwrap().contains(&agent));

        let cookies = browser.cookies(&origin);
        let session = cookies
            .iter()
            .find(|c| c["name"] == "sf_browser")
            .unwrap_or_else(|| panic!("no session cookie: {cookies:?}"));
        assert_eq!(session["httpOnly"], true, "{session}");
        assert_eq!(session["sameSite"], "Strict", "{session}");
        assert_eq!(session["path"], "/", "{session}");
        assert_eq!(
            session["secure"], false,
            "plain http on loopback: {session}"
        );
        assert_eq!(
            browser.eval("document.cookie.includes('sf_browser')"),
            false,
            "script cannot read the session"
        );

        let counts = browser.eval(
            "[Number(sessionStorage.getItem('sf-test-high-s') || 0), Number(sessionStorage.getItem('sf-test-low-s') || 0)]",
        );
        let (high, low) = (counts[0].as_u64().unwrap(), counts[1].as_u64().unwrap());
        assert_eq!(high + low, proofs as u64, "one signature per proof");
        if high > 0 || proofs >= MAX_PROOFS {
            break (high, low);
        }
    };
    assert!(
        high > 0,
        "WebCrypto never gave a high-S signature in {proofs} proofs (low {low})"
    );
    eprintln!("{proofs} proofs in the browser: {high} high-S normalized, {low} low-S");

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&data);
}
