//! The Stripe adapter behind [`PaymentProvider`] (`platform/docs/billing.md`, "Vendor adapter record, 11 December
//! 2026"). This file and that record are the only places the vendor is named
//! (`payments::tests::no_vendor_is_named_outside_an_adapter`).
//!
//! **The pick, 11 December 2026.** Stripe was picked by the "Buy versus build" procedure of the engineering
//! strategy (section 3) under the owner decision of 11 December 2026 ("Optional items built against local real
//! counterparts", section 4). Canon names no vendor. Stripe publishes an offline mock of its API (`stripe-mock`)
//! and documents its webhook signature scheme, so the adapter is proven against the vendor's own counterpart with
//! no account and no network. The pick is swappable: another vendor writes its own `payment_adapter_<name>.rs`.
//!
//! **Buy versus build.** No Stripe SDK is linked. The adapter is Platform's own thin client over `ureq` (one form
//! POST) and `ring` (one HMAC-SHA256 check), both already linked. An SDK changes on the vendor's strategy, and
//! Platform would then follow it (strategy, "Buy versus build" step 4).
//!
//! **Open a session.** `POST <api>/v1/checkout/sessions`, form-encoded, with the secret API key as a bearer token
//! and Platform's payment ID as the `Idempotency-Key`. The session is `mode=payment`: one line item of the amount,
//! quantity 1, paid once. No recurring price, subscription or interval is ever sent. The answer's `id` is the
//! session and its `url` is the hosted checkout page the payer goes to. Any failure is an outage
//! ([`PaymentError::Unavailable`], `503`): the payer did nothing wrong.
//!
//! **A settlement notice.** Stripe delivers a webhook event with a `Stripe-Signature` header. The notice this
//! adapter verifies is the header value, one newline, then the raw body exactly as delivered:
//! `t=<unix seconds>,v1=<hex>[,v1=<hex>...]\n<body>`. Stripe's published scheme signs `"<t>.<body>"` with
//! HMAC-SHA256 under the endpoint's signing secret (`whsec_...`). A notice is accepted when any `v1` matches,
//! so a secret being rolled over still verifies. A `t` older than the tolerance (300 seconds, Stripe's own
//! default) is [`PaymentError::Expired`], and one further ahead is [`PaymentError::Forged`]. A wrong signature, a
//! changed body, or a malformed header is [`PaymentError::Forged`].
//!
//! The settled event is `checkout.session.completed` or `checkout.session.async_payment_succeeded`, whose session
//! has `payment_status` `paid`. It settles the session `data.object.id` for `amount_total` of `currency` (Stripe
//! writes it lowercase, Platform uppercase). The settlement key is the session's `payment_intent`: one per payment,
//! the same in every delivery of every event for it. A verified event of any other kind, or for an unpaid session,
//! is refused with [`PaymentError::Invalid`] and credits nothing.
//!
//! **Not done here.** Selecting this adapter by configuration, carrying the `Stripe-Signature` header through
//! `POST /v1/payments/notify`, and instrument verification. [`StripeProvider::verify_instrument`] verifies no
//! instrument, so the adapter offers no advance. The record in `billing.md` lists what the tier does not prove.

use std::io::Read;
use std::time::Duration;

use ring::hmac;
use serde_json::Value;

use crate::payments::{unix_now, Instrument, PaymentError, PaymentProvider, Session, Settlement};

/// The name Platform records for payments this adapter opens.
pub const NAME: &str = "stripe";

/// How far a notice's `t` may be from Platform's clock, in seconds. Stripe's libraries default to 300.
pub const TOLERANCE_SECS: u64 = 300;

/// The most an answer to "open a session" may hold, in bytes. A checkout session object is a few kilobytes.
const MAX_ANSWER_BYTES: u64 = 256 * 1024;

/// The longest session ID Platform stores.
const MAX_SESSION_ID: usize = 255;

/// The events that say a checkout session was paid.
const PAID_EVENTS: [&str; 2] = [
    "checkout.session.completed",
    "checkout.session.async_payment_succeeded",
];

/// Stripe, reached over its HTTP API. The API key and the webhook signing secret are held only in memory.
pub struct StripeProvider {
    api: String,
    api_key: String,
    webhook: hmac::Key,
    return_url: String,
    client: ureq::Agent,
}

impl StripeProvider {
    /// `api` is the API base (`https://api.stripe.com`, or a `stripe-mock` on loopback). `api_key` is a secret key
    /// (`sk_...`), `webhook_secret` the endpoint's signing secret (`whsec_...`), and `return_url` the `https` page
    /// the hosted checkout sends the payer back to, for success and cancel alike.
    pub fn new(
        api: &str,
        api_key: &str,
        webhook_secret: &str,
        return_url: &str,
        timeout: Duration,
    ) -> Result<StripeProvider, String> {
        let api = api.trim().trim_end_matches('/');
        let http = |u: &str| {
            (u.starts_with("https://") || u.starts_with("http://"))
                && !u.contains(char::is_whitespace)
        };
        if !http(api) {
            return Err("the Stripe API base is not an http or https URL".into());
        }
        if !http(return_url) {
            return Err("the Stripe return URL is not an http or https URL".into());
        }
        if !api_key.starts_with("sk_") || api_key.contains(char::is_whitespace) {
            return Err("the Stripe API key is not a secret key (sk_...)".into());
        }
        if !webhook_secret.starts_with("whsec_") || webhook_secret.len() < 16 {
            return Err("the Stripe webhook secret is not a signing secret (whsec_...)".into());
        }
        Ok(StripeProvider {
            api: api.to_string(),
            api_key: api_key.to_string(),
            webhook: hmac::Key::new(hmac::HMAC_SHA256, webhook_secret.as_bytes()),
            return_url: return_url.to_string(),
            client: ureq::AgentBuilder::new()
                .timeout(timeout)
                .redirects(0)
                .build(),
        })
    }

    /// Check the `Stripe-Signature` header over `body` at Platform's clock `now`, and return its `t`.
    fn verify_signature(&self, header: &str, body: &str, now: u64) -> Result<u64, PaymentError> {
        let mut t: Option<u64> = None;
        let mut v1: Vec<Vec<u8>> = Vec::new();
        for part in header.trim().split(',') {
            let (k, v) = part.trim().split_once('=').ok_or(PaymentError::Forged)?;
            match k {
                "t" => {
                    if t.is_some() {
                        return Err(PaymentError::Forged);
                    }
                    t = Some(v.parse().map_err(|_| PaymentError::Forged)?);
                }
                "v1" => v1.push(hex::decode(v).map_err(|_| PaymentError::Forged)?),
                // Other schemes (`v0` is test-mode only) carry no proof this adapter accepts.
                _ => {}
            }
        }
        let t = t.ok_or(PaymentError::Forged)?;
        let signed = format!("{t}.{body}");
        if !v1
            .iter()
            .any(|sig| hmac::verify(&self.webhook, signed.as_bytes(), sig).is_ok())
        {
            return Err(PaymentError::Forged);
        }
        if t.saturating_add(TOLERANCE_SECS) < now {
            return Err(PaymentError::Expired);
        }
        if t > now.saturating_add(TOLERANCE_SECS) {
            return Err(PaymentError::Forged);
        }
        Ok(t)
    }

    /// [`PaymentProvider::verify_settlement`] at Platform's clock `now`.
    fn settlement_at(&self, notice: &str, now: u64) -> Result<Settlement, PaymentError> {
        let (header, body) = notice.split_once('\n').ok_or(PaymentError::Forged)?;
        let t = self.verify_signature(header.trim_end_matches('\r'), body, now)?;
        // The body is authentic from here on. What follows is whether it is a paid checkout.
        let event: Value = serde_json::from_str(body).map_err(|_| PaymentError::Forged)?;
        let kind = event["type"].as_str().unwrap_or("");
        if !PAID_EVENTS.contains(&kind) {
            return Err(PaymentError::Invalid(format!(
                "a {kind:?} event settles no payment"
            )));
        }
        let session = &event["data"]["object"];
        if session["object"] != "checkout.session" || session["payment_status"] != "paid" {
            return Err(PaymentError::Invalid(
                "the event's checkout session is not paid".into(),
            ));
        }
        let text = |k: &str| {
            session[k]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .ok_or_else(|| PaymentError::Invalid(format!("the paid session has no {k}")))
        };
        Ok(Settlement {
            session_id: text("id")?,
            amount_minor: session["amount_total"]
                .as_u64()
                .ok_or_else(|| PaymentError::Invalid("the paid session has no amount".into()))?,
            currency: text("currency")?.to_ascii_uppercase(),
            settlement_key: text("payment_intent")?,
            issued_at: t,
        })
    }
}

/// The `Stripe-Signature` header value for `body` at `t`, by Stripe's published scheme: `t=<t>,v1=<hex
/// HMAC-SHA256 of "<t>.<body>" under the signing secret>`. Stripe's side of a test uses it, because `stripe-mock`
/// delivers no webhook.
#[cfg(test)]
pub(crate) fn signature_header(secret: &str, t: u64, body: &str) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let tag = hmac::sign(&key, format!("{t}.{body}").as_bytes());
    format!("t={t},v1={}", hex::encode(tag.as_ref()))
}

fn unavailable(why: &str) -> PaymentError {
    PaymentError::Unavailable(format!("Stripe failed: {why}"))
}

impl PaymentProvider for StripeProvider {
    fn name(&self) -> &'static str {
        NAME
    }

    fn open_session(
        &self,
        payment_id: &str,
        amount_minor: u64,
        currency: &str,
    ) -> Result<Session, PaymentError> {
        let amount = amount_minor.to_string();
        let currency = currency.to_ascii_lowercase();
        let form: [(&str, &str); 9] = [
            ("mode", "payment"),
            ("client_reference_id", payment_id),
            ("metadata[payment_id]", payment_id),
            ("line_items[0][quantity]", "1"),
            ("line_items[0][price_data][currency]", &currency),
            ("line_items[0][price_data][unit_amount]", &amount),
            (
                "line_items[0][price_data][product_data][name]",
                "Superfield usage",
            ),
            ("success_url", &self.return_url),
            ("cancel_url", &self.return_url),
        ];
        let res = self
            .client
            .post(&format!("{}/v1/checkout/sessions", self.api))
            .set("authorization", &format!("Bearer {}", self.api_key))
            .set("idempotency-key", payment_id)
            .send_form(&form)
            .map_err(|e| match e {
                ureq::Error::Status(code, _) => unavailable(&format!("it answered {code}")),
                ureq::Error::Transport(_) => unavailable("it did not answer"),
            })?;
        let mut body = Vec::new();
        res.into_reader()
            .take(MAX_ANSWER_BYTES + 1)
            .read_to_end(&mut body)
            .map_err(|_| unavailable("its answer was cut off"))?;
        if body.len() as u64 > MAX_ANSWER_BYTES {
            return Err(unavailable("its answer is too large"));
        }
        let doc: Value =
            serde_json::from_slice(&body).map_err(|_| unavailable("its answer is not JSON"))?;
        let (Some(id), Some(url)) = (doc["id"].as_str(), doc["url"].as_str()) else {
            return Err(unavailable("its answer lacks a session or a checkout URL"));
        };
        if !id.starts_with("cs_") || id.len() > MAX_SESSION_ID || !url.starts_with("https://") {
            return Err(unavailable("its session or checkout URL is not acceptable"));
        }
        Ok(Session {
            session_id: id.to_string(),
            pay_url: url.to_string(),
        })
    }

    fn verify_settlement(&self, notice: &str) -> Result<Settlement, PaymentError> {
        self.settlement_at(notice, unix_now())
    }

    /// Not built: no instrument verifies through this adapter, so it offers no advance (`billing.md`, the record).
    fn verify_instrument(&self, _token: &str) -> Result<Instrument, PaymentError> {
        Err(PaymentError::Forged)
    }
}

#[cfg(test)]
mod tests {
    //! The scheme's own checks need nothing. The checkout against `stripe-mock` needs Docker and the pinned image,
    //! so it is `#[ignore]`d and run by hand (`ci/not-run-in-ci.tsv`, `platform/docs/hand-runs/`).

    use super::*;
    use crate::payments::tests::{credits, seeded, settlement_suite, Rig};
    use crate::payments::{apply_settlement, balance, checkout, Applied, NOTICE_TTL_SECS};

    /// `stripe-mock`, pinned by digest (the record in `billing.md` names the same one).
    const STRIPE_MOCK_IMAGE: &str = "stripe/stripe-mock@sha256:aa542a16527a73c5f81a10d3654fa7a1dd5cb46b51606f8c0c05cf7e8b814484";

    /// A random secret made for this run. No credential is in the repository.
    fn random(prefix: &str) -> String {
        let mut b = [0u8; 24];
        getrandom::fill(&mut b).unwrap();
        format!("{prefix}{}", hex::encode(b))
    }

    fn provider(api: &str, secret: &str) -> StripeProvider {
        StripeProvider::new(
            api,
            &random("sk_test_"),
            secret,
            "https://app.superfield.test/billing/return",
            Duration::from_secs(10),
        )
        .unwrap()
    }

    /// The body Stripe would deliver for a paid checkout session.
    fn event(kind: &str, session: &str, amount: u64, currency: &str, status: &str) -> String {
        serde_json::json!({
            "id": format!("evt_{session}"),
            "object": "event",
            "type": kind,
            "data": { "object": {
                "id": session,
                "object": "checkout.session",
                "mode": "payment",
                "payment_status": status,
                "payment_method_types": ["card"],
                "amount_total": amount,
                "currency": currency.to_ascii_lowercase(),
                "payment_intent": format!("pi_{session}"),
            }},
        })
        .to_string()
    }

    fn notice(secret: &str, t: u64, body: &str) -> String {
        format!("{}\n{body}", signature_header(secret, t, body))
    }

    /// Stripe's side of the settlement suite: it signs notices the way Stripe signs a webhook.
    struct StripeRig {
        provider: StripeProvider,
        secret: String,
    }

    impl Rig for StripeRig {
        fn provider(&self) -> &dyn PaymentProvider {
            &self.provider
        }
        fn notice(&self, session_id: &str, amount: u64, currency: &str, issued_at: u64) -> String {
            let body = event(PAID_EVENTS[0], session_id, amount, currency, "paid");
            notice(&self.secret, issued_at, &body)
        }
        fn forged(&self, session_id: &str, amount: u64, currency: &str) -> String {
            let body = event(PAID_EVENTS[0], session_id, amount, currency, "paid");
            notice(&random("whsec_"), unix_now(), &body)
        }
        fn tampered(&self, genuine: &str, amount: u64) -> String {
            let (header, body) = genuine.split_once('\n').unwrap();
            let mut doc: Value = serde_json::from_str(body).unwrap();
            doc["data"]["object"]["amount_total"] = amount.into();
            format!("{header}\n{doc}")
        }
    }

    /// The scheme is Stripe's published one: a vector computed outside this code (Python's `hmac`, SHA-256 over
    /// `"1700000000.{\"id\":\"evt_1\"}"` under `whsec_test_vector_secret`).
    #[test]
    fn the_signature_is_stripes_published_scheme() {
        assert_eq!(
            signature_header(
                "whsec_test_vector_secret",
                1_700_000_000,
                r#"{"id":"evt_1"}"#
            ),
            "t=1700000000,v1=badac81e2c6f6428bad5ac0b02c605d3b7d54bf37b9377c4a358c1119ffccb5c"
        );
    }

    /// A genuine notice settles the session, and every bad one is refused by name, without a database.
    #[test]
    fn a_signed_notice_verifies_and_bad_ones_are_refused() {
        let secret = random("whsec_");
        let p = provider("http://127.0.0.1:9", &secret);
        let now = 1_800_000_000;
        let body = event(PAID_EVENTS[0], "cs_test_1", 2001, "USD", "paid");
        let s = p.settlement_at(&notice(&secret, now, &body), now).unwrap();
        assert_eq!(
            s,
            Settlement {
                session_id: "cs_test_1".into(),
                amount_minor: 2001,
                currency: "USD".into(),
                settlement_key: "pi_cs_test_1".into(),
                issued_at: now,
            }
        );
        // The asynchronous success event settles too.
        let late = event(PAID_EVENTS[1], "cs_test_1", 2001, "USD", "paid");
        assert!(p.settlement_at(&notice(&secret, now, &late), now).is_ok());
        // A rolled secret: one of two signatures matches.
        let two = format!(
            "{},v1={}\n{body}",
            signature_header(&random("whsec_"), now, &body),
            signature_header(&secret, now, &body)
                .rsplit_once("v1=")
                .unwrap()
                .1
        );
        assert!(p.settlement_at(&two, now).is_ok());

        let forged = |n: &str| matches!(p.settlement_at(n, now), Err(PaymentError::Forged));
        // Another secret.
        assert!(forged(&notice(&random("whsec_"), now, &body)));
        // A tampered body under a genuine header.
        let header = signature_header(&secret, now, &body);
        assert!(forged(&format!(
            "{header}\n{}",
            body.replace("2001", "50000")
        )));
        // A genuine signature moved to another time.
        let sig = header.rsplit_once("v1=").unwrap().1;
        assert!(forged(&format!("t={},v1={sig}\n{body}", now - 1)));
        // Malformed.
        let junk = [
            String::new(),
            "no-newline".into(),
            "\n{}".into(),
            format!("v1={sig}\n{body}"),
            format!("t={now}\n{body}"),
            format!("t={now},t={now},v1={sig}\n{body}"),
            format!("t=x,v1={sig}\n{body}"),
            format!("t={now},v1=zz\n{body}"),
        ];
        for j in &junk {
            assert!(forged(j), "{j:?}");
        }
        // A timestamp outside the tolerance: too old is expired, too far ahead is not genuine.
        let old = now - TOLERANCE_SECS - 1;
        assert!(matches!(
            p.settlement_at(&notice(&secret, old, &body), now),
            Err(PaymentError::Expired)
        ));
        assert!(p
            .settlement_at(&notice(&secret, now - TOLERANCE_SECS, &body), now)
            .is_ok());
        assert!(forged(&notice(&secret, now + TOLERANCE_SECS + 1, &body)));
        // Genuine, but not a paid checkout.
        for b in [
            event("checkout.session.expired", "cs_test_1", 2001, "USD", "paid"),
            event(PAID_EVENTS[0], "cs_test_1", 2001, "USD", "unpaid"),
            event("payment_intent.succeeded", "cs_test_1", 2001, "USD", "paid"),
        ] {
            assert!(matches!(
                p.settlement_at(&notice(&secret, now, &b), now),
                Err(PaymentError::Invalid(_))
            ));
        }
    }

    #[test]
    fn a_bad_configuration_is_refused() {
        let ok = |api: &str, key: &str, secret: &str, ret: &str| {
            StripeProvider::new(api, key, secret, ret, Duration::from_secs(1)).is_ok()
        };
        let (api, key, secret, ret) = (
            "http://127.0.0.1:12111",
            "sk_test_x",
            "whsec_0123456789abcdef",
            "https://app.superfield.test/billing",
        );
        assert!(ok(api, key, secret, ret));
        assert!(!ok("ftp://x", key, secret, ret));
        assert!(!ok(api, "pk_test_x", secret, ret));
        assert!(!ok(api, key, "whsec_short", ret));
        assert!(!ok(api, key, "plain-secret-0123456789", ret));
        assert!(!ok(api, key, secret, "javascript:x"));
    }

    /// `stripe-mock` in a container on loopback, removed when the test ends.
    struct StripeMock {
        id: String,
        api: String,
    }

    impl StripeMock {
        fn start() -> StripeMock {
            let out = std::process::Command::new("docker")
                .args([
                    "run",
                    "-d",
                    "--rm",
                    "-p",
                    "127.0.0.1::12111",
                    STRIPE_MOCK_IMAGE,
                ])
                .output()
                .expect("docker runs");
            assert!(
                out.status.success(),
                "docker run: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let id = String::from_utf8(out.stdout).unwrap().trim().to_string();
            let mut mock = StripeMock {
                api: String::new(),
                id,
            };
            let out = std::process::Command::new("docker")
                .args(["port", &mock.id, "12111/tcp"])
                .output()
                .unwrap();
            let line = String::from_utf8(out.stdout).unwrap();
            let addr = line.lines().next().expect("a published port").trim();
            assert!(addr.starts_with("127.0.0.1:"), "{addr}");
            let api = format!("http://{addr}");
            // Wait until it answers: an unauthenticated call is refused with 401 once it serves.
            for _ in 0..100 {
                if let Err(ureq::Error::Status(401, _)) =
                    ureq::get(&format!("{api}/v1/checkout/sessions")).call()
                {
                    mock.api = api;
                    return mock;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            panic!("stripe-mock did not answer at {api}");
        }
    }

    impl Drop for StripeMock {
        fn drop(&mut self) {
            let _ = std::process::Command::new("docker")
                .args(["rm", "-f", &self.id])
                .output();
        }
    }

    /// Criteria legacy-3 and legacy-4, tier vendor-local-mock: checkout through the adapter opens a session on
    /// `stripe-mock`, a notice signed by Stripe's scheme settles it once and credits the prepaid balance once, a
    /// replay credits once, and another secret, an old timestamp and a tampered body are refused. The shared
    /// settlement suite runs over the adapter as it does over the mock, the HTTP provider and the second provider.
    #[test]
    #[ignore = "needs Docker and the pinned stripe-mock image: a hand run (ci/not-run-in-ci.tsv)"]
    fn checkout_against_stripe_mock_settles_once_and_refuses_bad_notices() {
        let mock = StripeMock::start();
        let secret = random("whsec_");
        let pg = melt_runtime::testpg::start();

        // The journey, with its rows printed for the record.
        let rig = StripeRig {
            provider: provider(&mock.api, &secret),
            secret: secret.clone(),
        };
        let p = rig.provider();
        let mut c = seeded(&pg, "stripe_journey");
        let k = checkout(&mut c, p, "agent-a", 500).unwrap();
        println!("stripe-mock {} at {}", STRIPE_MOCK_IMAGE, mock.api);
        println!(
            "session {} pay_url {} amount {} {}",
            k.session.session_id, k.session.pay_url, k.amount_minor, k.currency
        );
        assert!(k.session.session_id.starts_with("cs_test_"));
        assert!(k
            .session
            .pay_url
            .starts_with("https://checkout.stripe.com/"));
        let genuine = rig.notice(&k.session.session_id, 500, "USD", unix_now());
        println!("notice {genuine}");
        let Applied::New(credit) = apply_settlement(&mut c, p, &genuine).unwrap() else {
            panic!("the first notice was not new")
        };
        println!("settled {credit:?}");
        // Defeat run: the replay credits once.
        assert_eq!(
            apply_settlement(&mut c, p, &genuine).unwrap(),
            Applied::Replayed(credit.clone())
        );
        println!("replayed: credits {}", credits(&mut c));
        // Defeat runs: another secret, an old timestamp, a tampered body.
        let sid = &k.session.session_id;
        let other = rig.forged(sid, 500, "USD");
        assert!(matches!(
            apply_settlement(&mut c, p, &other),
            Err(PaymentError::Forged)
        ));
        println!("another secret: refused");
        let old = rig.notice(sid, 500, "USD", unix_now() - TOLERANCE_SECS - 1);
        assert!(matches!(
            apply_settlement(&mut c, p, &old),
            Err(PaymentError::Expired)
        ));
        println!("old timestamp: refused");
        assert!(matches!(
            apply_settlement(&mut c, p, &rig.tampered(&genuine, 50_000)),
            Err(PaymentError::Forged)
        ));
        println!("tampered body: refused");
        assert_eq!(credits(&mut c), "1");
        assert_eq!(balance(&mut c, "agent-a", "USD").unwrap(), 500);
        let rows = c
            .query(
                "select p.provider, p.provider_session, p.amount_minor::text, b.amount_minor::text, b.settlement_key
                 from payments p join balance_credits b using (payment_id)",
                &[],
            )
            .unwrap();
        println!("ledger {:?}", rows.rows);
        assert_eq!(rows.rows.len(), 1);
        drop(c);

        // The provider-neutral suite, over the adapter. Its expired notice is a day old, past the tolerance too.
        const { assert!(NOTICE_TTL_SECS > TOLERANCE_SECS) };
        let rig = StripeRig {
            provider: provider(&mock.api, &secret),
            secret,
        };
        settlement_suite(&pg, "stripe_suite", &rig);
        println!("settlement suite: passed over the adapter");
    }
}
