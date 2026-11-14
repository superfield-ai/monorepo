//! A browser, simulated in Rust the way the bootstrap page behaves: a P-256 installation key, a pairing
//! registered with it, and the browser-session proof signed the way WebCrypto signs: the challenge itself,
//! no domain prefix, `r || s` in 64 bytes. WebCrypto does not normalize S, so a high-S signature can be
//! produced on purpose; the page script normalizes it before it submits.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use serde_json::Value;

pub struct Browser {
    key: SigningKey,
    pub public: Vec<u8>,
}

/// A reply: status, `Set-Cookie`, body.
#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub cookie: Option<String>,
    pub body: String,
}

impl Reply {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }
}

/// One HTTP call with an optional cookie. Redirects are not followed.
pub fn call(url: &str, method: &str, cookie: Option<&str>, body: Option<&Value>) -> Reply {
    call_with(url, method, cookie, &[], body)
}

/// `call` with more request headers, such as the `Origin` and `Sec-Fetch-Site` a page on another origin sends.
pub fn call_with(
    url: &str,
    method: &str,
    cookie: Option<&str>,
    headers: &[(&str, &str)],
    body: Option<&Value>,
) -> Reply {
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(30))
        .redirects(0)
        .build();
    let mut req = agent.request(method, url).set("Accept", "application/json");
    if let Some(c) = cookie {
        req = req.set("Cookie", c);
    }
    for (name, value) in headers {
        req = req.set(name, value);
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
        cookie: res.header("set-cookie").map(str::to_string),
        body: res.into_string().unwrap(),
    }
}

impl Browser {
    pub fn new() -> Browser {
        let key = melt_auth::token::generate_signing_key().unwrap();
        let public = key.verifying_key().to_sec1_point(false).as_bytes().to_vec();
        Browser { key, public }
    }

    pub fn public_b64(&self) -> String {
        URL_SAFE_NO_PAD.encode(&self.public)
    }

    /// `POST /v1/pairings`, as the bootstrap page does. Returns the address and the pairing URL.
    pub fn register(&self, origin: &str) -> Reply {
        call(
            &format!("{origin}/v1/pairings"),
            "POST",
            None,
            Some(&serde_json::json!({ "public_key": self.public_b64() })),
        )
    }

    pub fn pair(&self, origin: &str) -> (String, String) {
        let r = self.register(origin);
        assert_eq!(r.status, 201, "{}", r.body);
        let doc = r.json();
        (
            doc["address"].as_str().unwrap().into(),
            doc["pairing_url"].as_str().unwrap().into(),
        )
    }

    /// Ask for a browser-session challenge. Returns the reply and, on 201, the challenge ID and message.
    pub fn challenge(&self, origin: &str) -> (Reply, Option<(String, Vec<u8>)>) {
        let r = call(
            &format!("{origin}/v1/browser-sessions/challenges"),
            "POST",
            None,
            Some(&serde_json::json!({ "public_key": self.public_b64() })),
        );
        let parsed = (r.status == 201).then(|| {
            let doc = r.json();
            (
                doc["challenge_id"].as_str().unwrap().to_string(),
                URL_SAFE_NO_PAD
                    .decode(doc["message"].as_str().unwrap())
                    .unwrap(),
            )
        });
        (r, parsed)
    }

    /// Sign as WebCrypto does, with S normalized to low as the page script does.
    pub fn sign_low_s(&self, message: &[u8]) -> Vec<u8> {
        let sig: Signature = self.key.sign(message);
        sig.normalize_s().to_bytes().to_vec()
    }

    /// Sign as WebCrypto may, with S high: the same signature, but `s` replaced by `n - s`.
    pub fn sign_high_s(&self, message: &[u8]) -> Vec<u8> {
        let low = self.sign_low_s(message);
        let (r, s) = low.split_at(32);
        let s = p256::NonZeroScalar::try_from(s).unwrap();
        let high = -*s;
        let mut out = r.to_vec();
        out.extend_from_slice(&high.to_bytes());
        out
    }

    pub fn submit(&self, origin: &str, id: &str, signature: &[u8]) -> Reply {
        call(
            &format!("{origin}/v1/browser-sessions"),
            "POST",
            None,
            Some(&serde_json::json!({
                "challenge_id": id,
                "public_key": self.public_b64(),
                "signature": URL_SAFE_NO_PAD.encode(signature),
            })),
        )
    }

    /// The whole proof. Returns the session cookie (`name=value`) on success, or the refusal.
    pub fn prove(&self, origin: &str) -> Result<String, Reply> {
        let (r, parsed) = self.challenge(origin);
        let Some((id, message)) = parsed else {
            return Err(r);
        };
        let r = self.submit(origin, &id, &self.sign_low_s(&message));
        match (r.status, &r.cookie) {
            (201, Some(c)) => Ok(c.split(';').next().unwrap().trim().to_string()),
            _ => Err(r),
        }
    }
}
