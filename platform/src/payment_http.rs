//! A provider-neutral HTTP payment provider (`platform/docs/billing.md`, "A configured provider").
//!
//! **Buy versus build, 15 November 2026** (steps in `docs/engineering-strategy.md`, "Buy versus build"). The
//! client is Platform's own thin layer over `ureq` and `serde_json`, which Platform already links, and over
//! `p256` for the notice check, which `payments.rs` already uses. It links no vendor SDK. A vendor SDK changes
//! on the vendor's strategy, and Platform would then follow it. The one call Platform makes is "open a session",
//! and the one check is a signature, so there is nothing a bought library does that is worth its coupling.
//!
//! **The contract a provider meets.** Platform asks, and the provider answers JSON:
//!
//! - `POST <endpoint>/sessions` with `{"payment_id", "amount_minor", "currency"}`. The answer is `200` with
//!   `{"session_id", "pay_url"}`. `pay_url` is the `http` or `https` page where the payer pays.
//! - `POST <endpoint>/instruments/verify` with `{"token"}`. The answer is `200` with `{"verified": true,
//!   "instrument_id"}` for a token the provider has verified, where `instrument_id` is its stable ID for the
//!   card or account behind it, or `{"verified": false}`. `404` or `422` also mean the token is not verified.
//!   Any other status, no answer, or a malformed answer is an outage (`PaymentError::Unavailable`, `503`).
//! - Later the provider delivers a settlement notice to `POST /v1/payments/notify`, as
//!   `base64url(payload).base64url(signature)`. The signature is ECDSA P-256 in the low-S form, over the payload
//!   bytes, by the key whose public half Platform holds. The payload is JSON with `provider` (the configured
//!   name), `session_id`, `amount_minor`, `currency`, `settlement_id` and `issued_at`.
//!
//! Which vendor speaks this, or what a vendor needs in front of it to speak it, is the owner's choice at any
//! time and lives in an adapter file (`payment_adapter_<name>.rs`). A vendor whose real notice format differs
//! writes its own [`PaymentProvider`] and replaces this one. Nothing here names a vendor.
//!
//! **Configuration** (a worker with `PLATFORM_PAYMENT_PROVIDER_URL` unset uses the mock):
//!
//! - `PLATFORM_PAYMENT_PROVIDER_URL`: the endpoint, `http` or `https`.
//! - `PLATFORM_PAYMENT_PROVIDER_NAME`: the name notices carry, lowercase letters, digits and `-`. Not `mock`.
//! - `PLATFORM_PAYMENT_NOTICE_KEY`: the provider's public key, an uncompressed SEC1 P-256 point in base64url.
//! - `PLATFORM_PAYMENT_PROVIDER_TIMEOUT_SECS`: optional, default 10.
//!
//! A URL set with a name or key missing, or any value malformed, stops the worker. It never falls back to the
//! mock for a half-configured provider.

use std::io::Read;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use p256::ecdsa::VerifyingKey;
use serde_json::{json, Value};

use crate::payments::{
    verify_notice, Instrument, PaymentError, PaymentProvider, Session, Settlement,
};

const DEFAULT_TIMEOUT_SECS: u64 = 10;
/// The most a provider's answer to "open a session" may hold, in bytes.
const MAX_ANSWER_BYTES: u64 = 64 * 1024;

/// A payment provider reached over HTTP. Its name, endpoint and notice key are configuration.
pub struct HttpProvider {
    name: &'static str,
    endpoint: String,
    key: VerifyingKey,
    client: ureq::Agent,
}

impl HttpProvider {
    /// Build a provider from its parts. `endpoint` is `http` or `https`, `name` is lowercase letters, digits
    /// and `-`, and `key` is the base64url SEC1 point that verifies its notices.
    pub fn new(
        name: &str,
        endpoint: &str,
        notice_key: &str,
        timeout: Duration,
    ) -> Result<HttpProvider, String> {
        if name.is_empty()
            || name == "mock"
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(format!(
                "payment provider name {name:?} is not lowercase letters, digits and '-', or is \"mock\""
            ));
        }
        let endpoint = endpoint.trim().trim_end_matches('/');
        if !(endpoint.starts_with("http://") || endpoint.starts_with("https://"))
            || endpoint.contains(char::is_whitespace)
        {
            return Err("the payment provider URL is not an http or https URL".into());
        }
        let raw = URL_SAFE_NO_PAD
            .decode(notice_key.trim())
            .map_err(|_| "the payment notice key is not base64url".to_string())?;
        let key = VerifyingKey::from_sec1_bytes(&raw)
            .map_err(|_| "the payment notice key is not a P-256 public key".to_string())?;
        Ok(HttpProvider {
            // A provider's name lives as long as the worker. One small allocation at start.
            name: Box::leak(name.to_string().into_boxed_str()),
            endpoint: endpoint.to_string(),
            key,
            client: ureq::AgentBuilder::new()
                .timeout(timeout)
                .redirects(0)
                .build(),
        })
    }

    /// The configured provider, or `None` when the environment names none.
    pub fn from_env() -> Result<Option<HttpProvider>, String> {
        let get = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let Some(url) = get("PLATFORM_PAYMENT_PROVIDER_URL") else {
            return Ok(None);
        };
        let need = |k: &str| {
            get(k).ok_or_else(|| {
                format!("{k} is not set, and PLATFORM_PAYMENT_PROVIDER_URL is: refusing to start")
            })
        };
        let secs = match get("PLATFORM_PAYMENT_PROVIDER_TIMEOUT_SECS") {
            None => DEFAULT_TIMEOUT_SECS,
            Some(v) => v
                .parse::<u64>()
                .ok()
                .filter(|s| (1..=120).contains(s))
                .ok_or("PLATFORM_PAYMENT_PROVIDER_TIMEOUT_SECS is not 1 to 120")?,
        };
        HttpProvider::new(
            &need("PLATFORM_PAYMENT_PROVIDER_NAME")?,
            &url,
            &need("PLATFORM_PAYMENT_NOTICE_KEY")?,
            Duration::from_secs(secs),
        )
        .map(Some)
    }
}

/// The provider could not be reached or answered badly. It is an outage, so it answers `503`, never a `400`.
fn unavailable(why: &str) -> PaymentError {
    PaymentError::Unavailable(format!("the payment provider failed: {why}"))
}

/// Read a provider's JSON answer, at most [`MAX_ANSWER_BYTES`].
fn read_json(res: ureq::Response) -> Result<Value, PaymentError> {
    let mut body = Vec::new();
    res.into_reader()
        .take(MAX_ANSWER_BYTES + 1)
        .read_to_end(&mut body)
        .map_err(|_| unavailable("its answer was cut off"))?;
    if body.len() as u64 > MAX_ANSWER_BYTES {
        return Err(unavailable("its answer is too large"));
    }
    serde_json::from_slice(&body).map_err(|_| unavailable("its answer is not JSON"))
}

impl PaymentProvider for HttpProvider {
    fn name(&self) -> &'static str {
        self.name
    }

    fn open_session(
        &self,
        payment_id: &str,
        amount_minor: u64,
        currency: &str,
    ) -> Result<Session, PaymentError> {
        let res = self
            .client
            .post(&format!("{}/sessions", self.endpoint))
            .set("content-type", "application/json")
            .send_string(
                &json!({
                    "payment_id": payment_id,
                    "amount_minor": amount_minor,
                    "currency": currency,
                })
                .to_string(),
            )
            .map_err(|e| match e {
                ureq::Error::Status(code, _) => unavailable(&format!("it answered {code}")),
                ureq::Error::Transport(_) => unavailable("it did not answer"),
            })?;
        let doc = read_json(res)?;
        let text = |k: &str| doc[k].as_str().filter(|s| !s.is_empty());
        let (Some(session_id), Some(pay_url)) = (text("session_id"), text("pay_url")) else {
            return Err(unavailable("its answer lacks a session or a pay URL"));
        };
        if session_id.len() > 128
            || !(pay_url.starts_with("https://") || pay_url.starts_with("http://"))
        {
            return Err(unavailable("its session or pay URL is not acceptable"));
        }
        Ok(Session {
            session_id: session_id.to_string(),
            pay_url: pay_url.to_string(),
        })
    }

    fn verify_settlement(&self, notice: &str) -> Result<Settlement, PaymentError> {
        verify_notice(&self.key, self.name, notice)
    }

    fn verify_instrument(&self, token: &str) -> Result<Instrument, PaymentError> {
        if token.is_empty() || token.len() > 512 {
            return Err(PaymentError::Forged);
        }
        let res = self
            .client
            .post(&format!("{}/instruments/verify", self.endpoint))
            .set("content-type", "application/json")
            .send_string(&json!({ "token": token }).to_string())
            .map_err(|e| match e {
                // The provider says it does not know this token: the caller's refusal, not an outage.
                ureq::Error::Status(404 | 422, _) => PaymentError::Forged,
                ureq::Error::Status(code, _) => unavailable(&format!("it answered {code}")),
                ureq::Error::Transport(_) => unavailable("it did not answer"),
            })?;
        let doc = read_json(res)?;
        if doc["verified"] != true {
            return Err(PaymentError::Forged);
        }
        match doc["instrument_id"].as_str() {
            Some(id) if !id.is_empty() && id.len() <= 128 => Ok(Instrument {
                instrument_id: id.to_string(),
            }),
            _ => Err(unavailable("its answer names no instrument")),
        }
    }
}

/// A local fixture provider for tests: an HTTP server on loopback that opens sessions and, on the test's
/// order, signs settlement notices. It is the provider's side of the contract above. It names no vendor and
/// needs no network and no account.
#[cfg(test)]
pub(crate) mod fixture {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use p256::ecdsa::SigningKey;

    use super::*;

    pub(crate) const NAME: &str = "fixture";

    pub(crate) struct Fixture {
        pub key: SigningKey,
        pub url: String,
        /// Every `POST /sessions` body the fixture received.
        pub requests: Arc<Mutex<Vec<Value>>>,
        /// While true the fixture answers `503`.
        pub down: Arc<AtomicBool>,
        /// The instrument tokens the fixture has verified, with their instrument IDs.
        pub instruments: Arc<Mutex<std::collections::HashMap<String, String>>>,
    }

    impl Fixture {
        /// Start the fixture. Its server thread ends with the test process.
        pub fn start() -> Fixture {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(Mutex::new(Vec::new()));
            let down = Arc::new(AtomicBool::new(false));
            let instruments = Arc::new(Mutex::new(std::collections::HashMap::new()));
            let (r, d, i) = (requests.clone(), down.clone(), instruments.clone());
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    serve(stream, &r, &d, &i);
                }
            });
            Fixture {
                key: melt_auth::token::generate_signing_key().unwrap(),
                url,
                requests,
                down,
                instruments,
            }
        }

        /// The payer's instrument is verified: `token` now verifies as `instrument_id`.
        pub fn verify_token(&self, token: &str, instrument_id: &str) {
            self.instruments
                .lock()
                .unwrap()
                .insert(token.into(), instrument_id.into());
        }

        /// The provider Platform configures: the fixture's endpoint and the public half of its key.
        pub fn provider(&self) -> HttpProvider {
            let point = self.key.verifying_key().to_sec1_point(false);
            HttpProvider::new(
                NAME,
                &self.url,
                &URL_SAFE_NO_PAD.encode(point.as_bytes()),
                Duration::from_secs(5),
            )
            .unwrap()
        }

        /// The signed notice the fixture delivers when `session_id` is paid.
        pub fn notice(&self, session_id: &str, amount: u64, currency: &str, issued: u64) -> String {
            self.notice_for(NAME, session_id, amount, currency, issued)
        }

        /// A signed notice that names another provider.
        pub fn notice_for(
            &self,
            provider: &str,
            session_id: &str,
            amount: u64,
            currency: &str,
            issued: u64,
        ) -> String {
            crate::payments::sign_payload(
                &self.key,
                &json!({
                    "provider": provider,
                    "session_id": session_id,
                    "amount_minor": amount,
                    "currency": currency,
                    "settlement_id": format!("fixture-settlement-{session_id}"),
                    "issued_at": issued,
                })
                .to_string(),
            )
        }
    }

    fn serve(
        stream: TcpStream,
        requests: &Mutex<Vec<Value>>,
        down: &AtomicBool,
        instruments: &Mutex<std::collections::HashMap<String, String>>,
    ) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() {
            return;
        }
        let route = line.trim().to_string();
        let mut length = 0usize;
        loop {
            line.clear();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                break;
            }
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = v.trim().parse().unwrap_or(0);
            }
        }
        let mut body = vec![0u8; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let (status, answer) = if down.load(Ordering::SeqCst) {
            ("503 Service Unavailable", String::new())
        } else if route.starts_with("POST /sessions ") {
            let doc: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            requests.lock().unwrap().push(doc.clone());
            let id = format!("fx-{}", doc["payment_id"].as_str().unwrap_or("?"));
            (
                "200 OK",
                json!({"session_id": id, "pay_url": format!("https://pay.invalid/{id}")})
                    .to_string(),
            )
        } else if route.starts_with("POST /instruments/verify ") {
            let doc: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let found = doc["token"]
                .as_str()
                .and_then(|t| instruments.lock().unwrap().get(t).cloned());
            (
                "200 OK",
                match found {
                    Some(id) => json!({"verified": true, "instrument_id": id}),
                    None => json!({"verified": false}),
                }
                .to_string(),
            )
        } else {
            ("404 Not Found", String::new())
        };
        let mut out = stream;
        let _ = write!(
            out,
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
            answer.len()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::Fixture;
    use super::*;

    fn key_of(f: &Fixture) -> String {
        URL_SAFE_NO_PAD.encode(f.key.verifying_key().to_sec1_point(false).as_bytes())
    }

    #[test]
    fn it_opens_a_session_over_http_and_names_the_configured_provider() {
        let f = Fixture::start();
        let p = f.provider();
        assert_eq!(p.name(), "fixture");
        let s = p.open_session("pay-1", 2001, "USD").unwrap();
        assert_eq!(s.session_id, "fx-pay-1");
        assert_eq!(s.pay_url, "https://pay.invalid/fx-pay-1");
        assert_eq!(
            f.requests.lock().unwrap()[0],
            json!({"payment_id": "pay-1", "amount_minor": 2001, "currency": "USD"})
        );
    }

    #[test]
    fn a_provider_that_is_down_or_unreachable_opens_no_session() {
        let f = Fixture::start();
        let p = f.provider();
        f.down.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(
            p.open_session("pay-2", 1, "USD"),
            Err(PaymentError::Unavailable(_))
        ));
        // Nothing listens on the port any more.
        let gone = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", l.local_addr().unwrap())
        };
        let q = HttpProvider::new("fixture", &gone, &key_of(&f), Duration::from_secs(2)).unwrap();
        assert!(matches!(
            q.open_session("pay-3", 1, "USD"),
            Err(PaymentError::Unavailable(_))
        ));
    }

    #[test]
    fn an_instrument_is_verified_by_the_provider_and_an_outage_is_not_a_refusal() {
        let f = Fixture::start();
        let p = f.provider();
        f.verify_token("tok-good", "card-1");
        assert_eq!(
            p.verify_instrument("tok-good").unwrap().instrument_id,
            "card-1"
        );
        // A token the provider does not know, or an empty one, is refused as unverified.
        assert!(matches!(
            p.verify_instrument("tok-other"),
            Err(PaymentError::Forged)
        ));
        assert!(matches!(p.verify_instrument(""), Err(PaymentError::Forged)));
        // An outage is not a refusal: Platform does not know, so it is `Unavailable`.
        f.down.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(
            p.verify_instrument("tok-good"),
            Err(PaymentError::Unavailable(_))
        ));
        let gone = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", l.local_addr().unwrap())
        };
        let q = HttpProvider::new("fixture", &gone, &key_of(&f), Duration::from_secs(2)).unwrap();
        assert!(matches!(
            q.verify_instrument("tok-good"),
            Err(PaymentError::Unavailable(_))
        ));
    }

    #[test]
    fn a_notice_that_names_another_provider_is_refused() {
        let f = Fixture::start();
        let p = f.provider();
        let now = crate::payments::NOTICE_TTL_SECS; // any number: only the name is judged
        let genuine = f.notice("fx-a", 5, "USD", now);
        assert!(p.verify_settlement(&genuine).is_ok());
        let other = f.notice_for("someone-else", "fx-a", 5, "USD", now);
        assert!(matches!(
            p.verify_settlement(&other),
            Err(PaymentError::Forged)
        ));
    }

    #[test]
    fn a_half_made_configuration_is_refused_and_never_falls_back() {
        let f = Fixture::start();
        let key = key_of(&f);
        let t = Duration::from_secs(1);
        let ok = |n: &str, u: &str, k: &str| HttpProvider::new(n, u, k, t).is_ok();
        assert!(ok("fixture", &f.url, &key));
        assert!(!ok("mock", &f.url, &key), "the mock's name is taken");
        assert!(!ok("Fixture", &f.url, &key));
        assert!(!ok("", &f.url, &key));
        assert!(!ok("fixture", "ftp://x", &key));
        assert!(!ok("fixture", "pay.example", &key));
        assert!(!ok("fixture", &f.url, "not a key"));
        assert!(!ok("fixture", &f.url, &URL_SAFE_NO_PAD.encode([4u8; 65])));
    }
}
