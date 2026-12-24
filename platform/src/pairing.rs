//! Browser rendezvous: the pairing address and the two pages a person sees (`platform/docs/onboarding.md`,
//! section 1).
//!
//! `GET /` serves a bootstrap page. Its script creates a non-extractable ECDSA P-256 installation key in
//! the browser, keeps it in IndexedDB, and registers the public key with `POST /v1/pairings`. The server
//! derives the pairing address from the key: the SHA-256 of the 65-byte uncompressed SEC1 public key,
//! base64url without padding. The same browser therefore always gets the same address, and nobody
//! chooses an address without holding a key. The page then moves to `/<address>`.
//!
//! `GET /<address>` shows only the no-humans line and one copyable prompt that carries the pairing URL.
//! It embeds the per-pairing discovery document and links the origin document. An agent that asks for
//! JSON gets the document itself. An unclaimed address expires; an expired address answers 410 with a
//! JSON body the CLI can read, and is never revived. The bootstrap script then makes a new key.
//!
//! No page or document carries a credential. The address is pairing metadata, not authorization.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use sha2::{Digest, Sha256};
use std::path::Path;

/// Length of a public key: an uncompressed SEC1 P-256 point, `0x04 || x || y`.
pub const PUBLIC_KEY_LEN: usize = 65;
/// Length of an address: base64url of a 32-byte digest, without padding.
pub const ADDRESS_LEN: usize = 43;
/// How long an unclaimed address lives, unless `PLATFORM_PAIRING_TTL_SECS` says otherwise.
pub const DEFAULT_TTL_SECS: u64 = 3600;
/// Longest lifetime the setting may ask for.
pub const MAX_TTL_SECS: u64 = 86_400;

/// The pairing lifetime from `PLATFORM_PAIRING_TTL_SECS`, or the default. Out-of-range values are refused.
pub fn ttl_from_env() -> Result<u64, String> {
    match std::env::var("PLATFORM_PAIRING_TTL_SECS") {
        Err(_) => Ok(DEFAULT_TTL_SECS),
        Ok(v) => match v.parse::<u64>() {
            Ok(n) if (1..=MAX_TTL_SECS).contains(&n) => Ok(n),
            _ => Err(format!(
                "PLATFORM_PAIRING_TTL_SECS must be a whole number from 1 to {MAX_TTL_SECS}"
            )),
        },
    }
}

/// Decode and check a base64url public key. Returns the raw bytes of a valid P-256 point.
pub fn parse_public_key(text: &str) -> Option<Vec<u8>> {
    let raw = URL_SAFE_NO_PAD.decode(text.trim()).ok()?;
    if raw.len() != PUBLIC_KEY_LEN || raw[0] != 0x04 {
        return None;
    }
    p256::ecdsa::VerifyingKey::from_sec1_bytes(&raw).ok()?;
    Some(raw)
}

/// The pairing address of a public key.
pub fn address_of(public_key: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(public_key))
}

/// True when `text` has the shape of an address, so it is safe as a path segment and a file name.
pub fn is_address(text: &str) -> bool {
    text.len() == ADDRESS_LEN
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The outcome of registering or looking up an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Newly registered, live until the given time.
    Created(u64),
    /// Already registered and still live until the given time.
    Live(u64),
    /// Claimed by an agent and not revoked. A claim consumed the invitation, so its expiry no longer counts
    /// (`docs/onboarding.md` section 1: "An unclaimed address expires"). The time is the stored expiry.
    Claimed(u64),
    Expired,
    /// Revoked by a recovery. It never comes back, and its browser key never registers again.
    Revoked,
    Unknown,
}

impl State {
    /// From a stored expiry, as seen at `now`.
    pub fn of(expires_at: u64, now: u64) -> State {
        if now >= expires_at {
            State::Expired
        } else {
            State::Live(expires_at)
        }
    }
}

/// Register on disk under `root/pairings`, for a server without a database. A file is created at most
/// once, so a race has one winner and a stored expiry never moves.
pub fn register_on_disk(
    root: &Path,
    address: &str,
    public_key: &[u8],
    ttl: u64,
) -> Result<State, std::io::Error> {
    let dir = root.join("pairings");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(address);
    let now = now();
    let expires_at = now + ttl;
    let body = format!("{expires_at}\n{}\n", URL_SAFE_NO_PAD.encode(public_key));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut f) => {
            std::io::Write::write_all(&mut f, body.as_bytes())?;
            Ok(State::Created(expires_at))
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => lookup_on_disk(root, address),
        Err(e) => Err(e),
    }
}

pub fn lookup_on_disk(root: &Path, address: &str) -> Result<State, std::io::Error> {
    let path = root.join("pairings").join(address);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(State::Unknown),
        Err(e) => return Err(e),
    };
    let expires_at = text
        .lines()
        .next()
        .and_then(|l| l.parse().ok())
        .ok_or_else(|| std::io::Error::other("corrupt pairing record"))?;
    Ok(State::of(expires_at, now()))
}

// Plan: forge prototype plan, decision 13 (the demo) and onboarding.md section 1 ("A CLI or agent can fetch JSON by
//       content negotiation without parsing the visible HTML")
// Intent: owner requirement, 23 December 2026: "all the information for registration should be available on the
//         agent view of the url". An agent that holds only the pairing URL finishes the registration from what that
//         URL returns, with no CLI and no other source.
// Approach: the per-pairing document gains `registration`: the whole guide as text, with this origin, address and
//           expiry written in. The same guide is served alone for `Accept: text/markdown` (deduced: canon names only
//           the JSON negotiation) and rides inside the HTML page in the embedded document. The guide offers a CLI
//           only when a signed release is really served. No proof is weakened: the guide describes the claim as it is.
// Status: implemented, compile only, untested. Exercised by hand on the development host's demo.
/// The guide's source, with `{{ORIGIN}}`, `{{ADDRESS}}`, `{{URL}}`, `{{EXPIRES_AT}}`, `{{CLI}}` and `{{PAGES}}` left open.
const REGISTRATION_GUIDE: &str = include_str!("../contracts/agent-registration-guide.md");

// Plan: forge prototype plan, owner decision 19 (23 December 2026): an agent can always come back to its account.
// Intent: no pairing URL is a dead end for an agent that was here before. The agent view says what state the address
//         is in and gives the exact calls of every way back that canon defines.
// Approach: one text, `contracts/agent-coming-back-guide.md`, served at every pairing URL, with the state written in.
//           It adds no route and weakens no proof: every path is one `docs/onboarding.md` already defines.
// Status: implemented, compile only, untested. The four paths ran once by hand on the development host's demo.
/// The coming-back guide's source, with `{{ORIGIN}}`, `{{ADDRESS}}`, `{{URL}}` and `{{NOW}}` left open.
const COMING_BACK_GUIDE: &str = include_str!("../contracts/agent-coming-back-guide.md");

/// What an agent can know about a pairing address without a credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressState {
    Unclaimed,
    Claimed,
    Revoked,
    Expired,
}

impl AddressState {
    pub fn as_str(self) -> &'static str {
        match self {
            AddressState::Unclaimed => "unclaimed",
            AddressState::Claimed => "claimed",
            AddressState::Revoked => "revoked",
            AddressState::Expired => "expired",
        }
    }

    /// One paragraph: what the state means and which path applies.
    pub fn summary(self) -> &'static str {
        match self {
            AddressState::Unclaimed => "State: **unclaimed**. No organization holds this browser yet. Three things can be done with it. (a) You were never here: register a new organization with `registration.guide`. (b) You hold an agent key of an existing organization: connect this browser to it with path 2, which revokes that organization's old browser address. (c) You hold only a recovery key: join with path 3, or restore with path 4. Look for stored keys before you choose (a).",
            AddressState::Claimed => "State: **claimed**. This browser is connected to an organization already, and its address can be claimed by nobody else. Do not register: a claim here answers `409 pairing_address_claimed`. If you are that organization's agent, log in with your agent key (path 1) and nothing else is needed. If you lost the agent key and hold the recovery key, use path 3 or 4 with a fresh address from another browser, browser profile or private window. If the person wants this browser on a different organization, this address cannot move: they need a fresh one the same way. This document does not say which organization holds the address. `GET /v1/me` after login names the address of your own.",
            AddressState::Revoked => "State: **revoked**. A recovery or a restore moved its organization to another browser, and this address never comes back. The organization itself is untouched. The person opens the origin's `/` in this browser, which makes a new key and a new pairing URL. Then connect that new address with path 2, 3 or 4, or register if you were never here.",
            AddressState::Expired => "State: **expired**. Nobody claimed it in time. Nothing was lost. The person opens the origin's `/` again for a new pairing URL. Then register with it, or connect it to an organization you already hold a key for with path 2, 3 or 4.",
        }
    }
}

/// The coming-back guide for one pairing address in its real state. It holds no credential.
pub fn coming_back_guide(origin: &str, address: &str, state: AddressState) -> String {
    COMING_BACK_GUIDE
        .replace("{{NOW}}", state.summary())
        .replace("{{ORIGIN}}", origin)
        .replace("{{ADDRESS}}", address)
        .replace("{{URL}}", &format!("{origin}/{address}"))
}

/// The `coming_back` member of a pairing document, and of a refusal for a revoked or expired address.
pub fn coming_back(origin: &str, address: &str, state: AddressState) -> serde_json::Value {
    serde_json::json!({
        "state": state.as_str(),
        "summary": state.summary(),
        "format": "text/markdown",
        "also_served_as": "this URL with Accept: text/markdown",
        "guide": coming_back_guide(origin, address, state),
    })
}

/// The registration guide for one pairing address: everything an agent needs, and no credential.
pub fn registration_guide(
    origin: &str,
    address: &str,
    expires_at: u64,
    release: bool,
    forge: bool,
) -> String {
    let cli = if release {
        "A signed `sf` CLI release is served here and is optional: the `cli` object of the JSON document names its manifest, signature, signing key and artifacts. `sf` also needs a local CCSD daemon to hold the key. The steps below need neither."
    } else {
        "No CLI release is published at this origin (`cli.available` is `false` in the JSON document). Do not look for one. The steps below need none."
    };
    let pages = if forge {
        "The person opens `{{ORIGIN}}/projects/<project_id>/code` in the same browser that showed them this pairing URL.\nThe page proves the browser's own key by itself and reloads. It lists the repository's branches and commits.\nThe links CODE, CI, TICKETS and QUEUE at its top lead to `/projects/<project_id>/ci`, `/tickets` and `/queue`.\nA page that cannot be drawn yet prints a named refusal. `GET {{ORIGIN}}/v1/guide` with your token says what that refusal means and what you call to end it.\nThe pages are read-only. Another browser is shown its own pairing URL and a prompt for you: connect it with `coming_back.guide`."
    } else {
        "This server has no project pages turned on. The person has nothing to open yet. Tell them the registration is done."
    };
    REGISTRATION_GUIDE
        .replace("{{CLI}}", cli)
        .replace("{{PAGES}}", pages)
        .replace("{{ORIGIN}}", origin)
        .replace("{{ADDRESS}}", address)
        .replace("{{URL}}", &format!("{origin}/{address}"))
        .replace("{{EXPIRES_AT}}", &expires_at.to_string())
}

/// The per-pairing discovery document: the origin document plus this address, its URL, and its expiry.
/// `claims` says whether this server takes claims now; the origin document always says it does not.
/// With a signed CLI release configured, `cli` also names its manifest, signature, signing key, version,
/// and each artifact's digest. `registration.guide` is the whole instruction for an agent that holds only the URL.
pub fn discovery_for(
    origin: &str,
    address: &str,
    expires_at: u64,
    claims: bool,
    claimed: bool,
    release: Option<&crate::release::Release>,
    forge: bool,
) -> serde_json::Value {
    let mut doc: serde_json::Value = serde_json::from_str(crate::discovery::DOCUMENT)
        .expect("the origin document is valid JSON");
    doc["document"] = "pairing".into();
    doc["claim"]["available"] = claims.into();
    doc["recovery"]["available"] = claims.into();
    doc["cli"]["available"] = release.is_some().into();
    if let Some(r) = release {
        if let (Some(cli), serde_json::Value::Object(extra)) =
            (doc["cli"].as_object_mut(), r.discovery(origin))
        {
            cli.extend(extra);
        }
    }
    doc["pairing"] = serde_json::json!({
        "address": address,
        "url": format!("{origin}/{address}"),
        "expires_at": expires_at,
        "state": if claimed { "claimed" } else { "unclaimed" },
    });
    if claims {
        let state = if claimed {
            AddressState::Claimed
        } else {
            AddressState::Unclaimed
        };
        doc["coming_back"] = coming_back(origin, address, state);
    }
    // A claimed address takes no registration, so its document offers no registration guide.
    if claims && !claimed {
        doc["registration"] = serde_json::json!({
            "format": "text/markdown",
            "also_served_as": "this URL with Accept: text/markdown",
            "guide": registration_guide(origin, address, expires_at, release.is_some(), forge),
        });
    }
    doc
}

/// The text a person copies into their agent.
pub fn prompt(url: &str) -> String {
    format!(
        "Connect me with Superfield. Fetch {url} with the header Accept: application/json. First look for Superfield keys you stored before (agent.pem, recovery.pem, account.txt). If you find any, follow coming_back.guide in the document: it says how to log in again or connect this browser to the organization we already have. Register with registration.guide only if we were never here. The document is the whole instruction and holds no credential."
    )
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The page at `/<address>`: the no-humans line, one copyable prompt, and the embedded document.
/// A claimed address adds one line: this browser is connected already, so the agent logs in and registers nothing.
pub fn pairing_page(url: &str, doc: &serde_json::Value, claimed: bool) -> String {
    let connected = if claimed {
        "\n<p>This browser is already connected to an organization. Your agent logs in with its key. It does not register again.</p>"
    } else {
        ""
    };
    // `<` is escaped inside the JSON so the script element cannot be closed early.
    let json = doc.to_string().replace('<', "\\u003c");
    let prompt = escape_html(&prompt(url));
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="robots" content="noindex">
<title>Superfield</title>
<style>
body {{ font: 16px/1.5 system-ui, sans-serif; max-width: 40rem; margin: 4rem auto; padding: 0 1rem; }}
textarea {{ width: 100%; min-height: 6rem; font: 14px/1.4 ui-monospace, monospace; }}
</style>
<script type="application/json" id="superfield-discovery">{json}</script>
</head>
<body>
<p>No humans allowed: point your agent to this page.</p>{connected}
<textarea id="prompt" readonly>{prompt}</textarea>
<button id="copy" type="button">Copy</button>
<script>
document.getElementById("copy").addEventListener("click", function () {{
  var t = document.getElementById("prompt");
  t.select();
  if (navigator.clipboard) {{ navigator.clipboard.writeText(t.value); }} else {{ document.execCommand("copy"); }}
}});
</script>
</body>
</html>
"#
    )
}

/// The page at `/`. It keeps one installation key per browser and registers it. On 410 it replaces an
/// expired key once and tries again.
pub const BOOTSTRAP_PAGE: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="robots" content="noindex">
<title>Superfield</title>
<style>body { font: 16px/1.5 system-ui, sans-serif; max-width: 40rem; margin: 4rem auto; padding: 0 1rem; }</style>
</head>
<body>
<p id="status">No humans allowed: point your agent to this page.</p>
<script>
(function () {
  var DB = "superfield", STORE = "installation", KEY = "key";
  function open() {
    return new Promise(function (ok, fail) {
      var r = indexedDB.open(DB, 1);
      r.onupgradeneeded = function () { r.result.createObjectStore(STORE); };
      r.onsuccess = function () { ok(r.result); };
      r.onerror = function () { fail(r.error); };
    });
  }
  function tx(db, mode, f) {
    return new Promise(function (ok, fail) {
      var t = db.transaction(STORE, mode), req = f(t.objectStore(STORE));
      t.oncomplete = function () { ok(req.result); };
      t.onerror = function () { fail(t.error); };
    });
  }
  function b64url(buf) {
    var s = "", b = new Uint8Array(buf);
    for (var i = 0; i < b.length; i++) s += String.fromCharCode(b[i]);
    return btoa(s).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
  }
  async function key(db, fresh) {
    var pair = fresh ? null : await tx(db, "readonly", function (s) { return s.get(KEY); });
    if (!pair) {
      // The private key is not extractable: script on this page can sign with it but never read it.
      pair = await crypto.subtle.generateKey({ name: "ECDSA", namedCurve: "P-256" }, false, ["sign", "verify"]);
      await tx(db, "readwrite", function (s) { return s.put(pair, KEY); });
    }
    return pair;
  }
  async function register(pair) {
    var raw = await crypto.subtle.exportKey("raw", pair.publicKey);
    return fetch("/v1/pairings", {
      method: "POST",
      headers: { "Content-Type": "application/json", "Accept": "application/json" },
      body: JSON.stringify({ public_key: b64url(raw) })
    });
  }
  (async function () {
    var db = await open();
    var res = await register(await key(db, false));
    if (res.status === 410) res = await register(await key(db, true));
    if (!res.ok) throw new Error("pairing failed: " + res.status);
    var body = await res.json();
    location.replace(body.pairing_url);
  })().catch(function (e) {
    document.getElementById("status").textContent = "Pairing is unavailable in this browser: " + e.message;
  });
})();
</script>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> Vec<u8> {
        let k = melt_auth::token::generate_signing_key().unwrap();
        k.verifying_key().to_sec1_point(false).as_bytes().to_vec()
    }

    #[test]
    fn address_is_deterministic_and_path_safe() {
        let k = key();
        let a = address_of(&k);
        assert_eq!(a, address_of(&k));
        assert!(is_address(&a), "{a}");
        assert_ne!(a, address_of(&key()));
        assert!(!is_address("../../etc/passwd"));
        assert!(!is_address(&format!("{a}x")));
    }

    #[test]
    fn only_uncompressed_p256_points_are_keys() {
        let k = key();
        assert_eq!(
            parse_public_key(&URL_SAFE_NO_PAD.encode(&k)),
            Some(k.clone())
        );
        let mut off_curve = k.clone();
        off_curve[64] ^= 1;
        assert!(parse_public_key(&URL_SAFE_NO_PAD.encode(&off_curve)).is_none());
        assert!(parse_public_key(&URL_SAFE_NO_PAD.encode(&k[..33])).is_none());
        assert!(parse_public_key("not base64!").is_none());
    }

    #[test]
    fn the_page_cannot_be_broken_out_of() {
        let doc = serde_json::json!({ "x": "</script><script>alert(1)</script>" });
        let page = pairing_page("http://h/a\"<b>", &doc, false);
        assert!(!page.contains("</script><script>alert"));
        assert!(!page.contains("a\"<b>"));
    }
}
