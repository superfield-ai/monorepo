//! `sf`: the Superfield CLI an agent runs to pair with a pairing URL (`platform/docs/onboarding.md`,
//! section 2).
//!
//! ```text
//! sf pair <pairing-url> [--ccsd-socket PATH] [--state PATH]
//! sf whoami [--state PATH]
//! ```
//!
//! `sf pair` fetches the per-pairing discovery document, checks its protocol version, its claim
//! availability, and its signature domain, and follows the claim paths it names. The P-256 key lives in
//! the local CCSD daemon, reached through `melt_cred::ccsd::CcsdClient`; this process never holds a
//! private key. CCSD signs its own domain followed by the challenge, so `sf` refuses a document whose
//! domain differs from CCSD's. It also refuses a challenge that does not bind the origin it talks to, the
//! pairing address, and the key. On success it stores the session credential in the state file
//! (`state.rs`). The CCSD socket comes from `--ccsd-socket` or `SF_CCSD_SOCKET`.
//!
//! `sf whoami` calls `GET /v1/me` with the stored session and prints the principal.
//!
//! Every refusal prints one line on stderr that says what happened and what to do next, and exits 1.
//! A usage error exits 2. Nothing printed or stored is key material: CCSD never hands it out.

mod state;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_cred::ccsd::{CcsdClient, CcsdError, KeyInfo, Refusal, KEY_ID_LEN, SIGN_DOMAIN};
use serde_json::Value;

use state::State;

/// The onboarding protocol version this CLI speaks.
const PROTOCOL_VERSION: &str = "1";
const PROTOCOL: &str = "superfield-agent-onboarding";
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const CCSD_TIMEOUT: Duration = Duration::from_secs(10);
const USAGE: &str =
    "usage: sf pair <pairing-url> [--ccsd-socket PATH] [--state PATH] | sf whoami [--state PATH]";

/// A refusal: one line for the agent, and the exit code.
#[derive(Debug)]
pub struct Fail {
    message: String,
    code: u8,
}

impl Fail {
    pub fn new(message: impl Into<String>) -> Fail {
        Fail {
            message: message.into(),
            code: 1,
        }
    }

    pub fn usage(message: impl Into<String>) -> Fail {
        Fail {
            message: message.into(),
            code: 2,
        }
    }
}

type R<T> = Result<T, Fail>;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(f) => {
            // One line, always: an agent reads the last line of stderr.
            eprintln!("sf: {}", f.message.replace(['\n', '\r'], " "));
            ExitCode::from(f.code)
        }
    }
}

struct Args {
    command: String,
    url: Option<String>,
    socket: Option<PathBuf>,
    state: Option<PathBuf>,
}

fn parse(args: &[String]) -> R<Args> {
    let mut it = args.iter();
    let command = it.next().ok_or_else(|| Fail::usage(USAGE))?.clone();
    let mut out = Args {
        command,
        url: None,
        socket: None,
        state: None,
    };
    while let Some(a) = it.next() {
        let mut value = |name: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| Fail::usage(format!("{name} needs a value. {USAGE}")))
        };
        match a.as_str() {
            "--ccsd-socket" => out.socket = Some(value(a)?.into()),
            "--state" => out.state = Some(value(a)?.into()),
            s if s.starts_with('-') => {
                return Err(Fail::usage(format!("unknown option {s}. {USAGE}")))
            }
            s if out.url.is_none() => out.url = Some(s.to_string()),
            s => return Err(Fail::usage(format!("unexpected argument {s}. {USAGE}"))),
        }
    }
    Ok(out)
}

fn run(args: &[String]) -> R<()> {
    let a = parse(args)?;
    match a.command.as_str() {
        "pair" => {
            let url = a
                .url
                .ok_or_else(|| Fail::usage(format!("sf pair needs the pairing URL. {USAGE}")))?;
            let socket = socket_path(a.socket)?;
            pair(&url, &socket, &state::path(a.state)?)
        }
        "whoami" => {
            if let Some(extra) = a.url {
                return Err(Fail::usage(format!("unexpected argument {extra}. {USAGE}")));
            }
            whoami(&state::path(a.state)?)
        }
        "help" | "--help" | "-h" => {
            println!("{USAGE}");
            Ok(())
        }
        other => Err(Fail::usage(format!("unknown command {other}. {USAGE}"))),
    }
}

fn socket_path(flag: Option<PathBuf>) -> R<PathBuf> {
    flag.or_else(|| {
        std::env::var_os("SF_CCSD_SOCKET")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    })
    .ok_or_else(|| {
        Fail::usage(
            "sf needs the CCSD daemon's socket. Pass --ccsd-socket PATH or set SF_CCSD_SOCKET.",
        )
    })
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

// ---- The pairing URL ----

/// Split a pairing URL into its origin and its address. Plain `http` is allowed only for loopback, so a
/// session token never crosses a network in the clear.
fn split_pairing_url(url: &str) -> R<(String, String)> {
    let bad = || {
        Fail::usage(format!(
            "{url} is not a pairing URL. Copy the whole URL from the pairing page, like https://app.superfield.co/<address>."
        ))
    };
    let (scheme, rest) = url.split_once("://").ok_or_else(bad)?;
    let (host, path) = rest.split_once('/').ok_or_else(bad)?;
    let address = path.strip_suffix('/').unwrap_or(path);
    if host.is_empty() || host.contains(['@', '?', '#']) || !is_address(address) {
        return Err(bad());
    }
    match scheme {
        "https" => {}
        "http" if is_loopback(host) => {}
        "http" => {
            return Err(Fail::usage(format!(
                "{url} uses plain http to a remote host. Use the https pairing URL."
            )))
        }
        _ => return Err(bad()),
    }
    Ok((format!("{scheme}://{host}"), address.to_string()))
}

fn is_loopback(host: &str) -> bool {
    if host.starts_with("[::1]") {
        return true;
    }
    let name = host.split(':').next().unwrap_or("");
    name == "localhost" || name.starts_with("127.")
}

/// An address: base64url of a 32-byte digest, without padding.
fn is_address(text: &str) -> bool {
    text.len() == 43
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

// ---- HTTP ----

struct Reply {
    status: u16,
    body: Value,
}

impl Reply {
    fn error_code(&self) -> &str {
        self.body.get("error").and_then(Value::as_str).unwrap_or("")
    }
}

struct Http {
    agent: ureq::Agent,
    origin: String,
}

impl Http {
    fn new(origin: &str) -> Http {
        // No redirects: a credential is never carried to a place the document did not name.
        let agent = ureq::AgentBuilder::new()
            .timeout(HTTP_TIMEOUT)
            .redirects(0)
            .build();
        Http {
            agent,
            origin: origin.to_string(),
        }
    }

    fn call(
        &self,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<&Value>,
    ) -> R<Reply> {
        let url = format!("{}{path}", self.origin);
        let mut req = self
            .agent
            .request(method, &url)
            .set("Accept", "application/json");
        if let Some(t) = bearer {
            req = req.set("Authorization", &format!("Bearer {t}"));
        }
        let result = match body {
            Some(b) => req
                .set("Content-Type", "application/json")
                .send_string(&b.to_string()),
            None => req.call(),
        };
        let res = match result {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(ureq::Error::Transport(t)) => {
                return Err(Fail::new(format!(
                    "cannot reach {}: {t}. Check the URL and your network, then try again.",
                    self.origin
                )))
            }
        };
        let status = res.status();
        let text = res.into_string().unwrap_or_default();
        Ok(Reply {
            status,
            body: serde_json::from_str(&text).unwrap_or(Value::Null),
        })
    }
}

// ---- The discovery document ----

/// The claim paths the document names, after its checks pass.
#[derive(Debug, PartialEq, Eq)]
struct ClaimPaths {
    challenge: String,
    submit: String,
}

fn text<'a>(doc: &'a Value, pointer: &str) -> Option<&'a str> {
    doc.pointer(pointer).and_then(Value::as_str)
}

/// A path the document names. It must stay on the origin the agent fetched it from.
fn same_origin_path(doc: &Value, pointer: &str) -> R<String> {
    match text(doc, pointer) {
        Some(p) if p.starts_with('/') && !p.starts_with("//") && !p.contains(['\\', '@']) => {
            Ok(p.to_string())
        }
        _ => Err(Fail::new(format!(
            "the discovery document has no usable {pointer}. Update sf, or ask the Superfield operator."
        ))),
    }
}

/// Check the per-pairing document before any key is touched.
fn check_document(doc: &Value, origin: &str, address: &str) -> R<ClaimPaths> {
    if text(doc, "/protocol") != Some(PROTOCOL) {
        return Err(Fail::new(
            "the pairing URL did not return a Superfield discovery document. Check the URL.",
        ));
    }
    match text(doc, "/protocol_version") {
        Some(PROTOCOL_VERSION) => {}
        other => {
            return Err(Fail::new(format!(
                "the server speaks onboarding protocol {}, and this sf speaks {PROTOCOL_VERSION}. Install a matching sf release.",
                other.unwrap_or("(none)")
            )))
        }
    }
    let url = format!("{origin}/{address}");
    if text(doc, "/pairing/address") != Some(address) || text(doc, "/pairing/url") != Some(&url) {
        return Err(Fail::new(format!(
            "the discovery document names pairing {}, not {url}. Use the pairing URL exactly as the server shows it.",
            text(doc, "/pairing/url").unwrap_or("(none)")
        )));
    }
    if doc.pointer("/claim/available") != Some(&Value::Bool(true)) {
        return Err(claims_unavailable());
    }
    for (pointer, want) in [
        ("/key/algorithm", "ES256"),
        ("/key/curve", "P-256"),
        ("/claim/challenge_method", "POST"),
        ("/claim/submit_method", "POST"),
    ] {
        if text(doc, pointer) != Some(want) {
            return Err(Fail::new(format!(
                "the server asks for {pointer} {}, and sf supports only {want}. Install a matching sf release.",
                text(doc, pointer).unwrap_or("(none)")
            )));
        }
    }
    check_domain(text(doc, "/signature/domain"))?;
    Ok(ClaimPaths {
        challenge: same_origin_path(doc, "/claim/challenge_path")?,
        submit: same_origin_path(doc, "/claim/submit_path")?,
    })
}

/// CCSD prepends its own domain to every signature. A server that expects another domain cannot verify
/// it, and signing anyway would only spend the challenge.
fn check_domain(domain: Option<&str>) -> R<()> {
    let ours = b64(SIGN_DOMAIN);
    if domain == Some(ours.as_str()) {
        return Ok(());
    }
    Err(Fail::new(format!(
        "the server expects signature domain {}, but CCSD signs with {ours}. sf refuses to sign. Install a matching sf and ccsd.",
        domain.unwrap_or("(none)")
    )))
}

/// The challenge must bind what this agent believes: the origin it talks to, the address, and its key.
fn check_binding(message: &[u8], origin: &str, address: &str, public_key: &[u8]) -> R<()> {
    let has = |needle: &[u8]| message.windows(needle.len()).any(|w| w == needle);
    if has(format!("\norigin={origin}\n").as_bytes())
        && has(format!("\naddress={address}").as_bytes())
        && has(public_key)
    {
        return Ok(());
    }
    Err(Fail::new(format!(
        "the claim challenge does not bind origin {origin}, address {address}, and this key. sf refuses to sign. Ask for a new pairing URL."
    )))
}

fn claims_unavailable() -> Fail {
    Fail::new("this Superfield server does not take claims right now. Try again later, or ask the Superfield operator.")
}

fn expired_address() -> Fail {
    Fail::new("this pairing address has expired. Ask the person to open the Superfield home page again and give you the new pairing URL.")
}

/// Turn a Platform refusal into one actionable line.
fn refusal(step: &str, r: &Reply) -> Fail {
    let line = match (r.status, r.error_code()) {
        (410, "pairing_address_expired") => return expired_address(),
        (410, _) => "the claim challenge expired before it was answered. Run sf pair again.".into(),
        (404, "unknown_pairing_address") | (404, "") => {
            "the server does not know this pairing address. Check the URL, or ask for a new one.".into()
        }
        (409, "pairing_address_claimed") => "this pairing address is already claimed. If you claimed it, run sf whoami. Otherwise ask the person for a new pairing URL.".into(),
        (409, "claim_already_completed") => format!(
            "this claim already completed for agent {} and no new credential is issued. Run sf whoami with the state file that claimed it.",
            r.body.get("agent_id").and_then(Value::as_str).unwrap_or("(unknown)")
        ),
        (409, "conflicting_key") => "another key holds this address, or this key already belongs to another agent. Ask for a new pairing URL and pair with a new --state file.".into(),
        (401, _) => "Platform rejected the proof of possession. Run sf pair again for a fresh challenge. If it repeats, check that ccsd and sf match.".into(),
        (503, _) => return claims_unavailable(),
        (status, code) => format!(
            "{step} failed with HTTP {status}{}. Try again later, or ask the Superfield operator.",
            if code.is_empty() { String::new() } else { format!(" ({code})") }
        ),
    };
    Fail::new(line)
}

// ---- CCSD ----

fn ccsd_fail(socket: &std::path::Path, e: CcsdError) -> Fail {
    let s = socket.display();
    Fail::new(match e {
        CcsdError::Io(e) => format!(
            "cannot reach the CCSD daemon at {s}: {e}. Start ccsd with --socket {s} --allow-uid set to your UID, or point SF_CCSD_SOCKET at its socket."
        ),
        CcsdError::Refused(Refusal::Unauthorized) => format!(
            "the CCSD daemon at {s} refused this user. Restart ccsd with --allow-uid set to your UID."
        ),
        CcsdError::Refused(r) => format!(
            "the CCSD daemon at {s} refused the request ({r:?}). Check the ccsd log, then run sf pair again."
        ),
        CcsdError::Protocol(what) => format!(
            "the CCSD daemon at {s} did not speak protocol v1 ({what}). Install a ccsd that matches this sf."
        ),
        CcsdError::MessageTooLong => format!(
            "the claim challenge is too long for CCSD at {s} to sign. Ask the Superfield operator."
        ),
    })
}

fn decode_key_id(text: &str) -> Option<[u8; KEY_ID_LEN]> {
    URL_SAFE_NO_PAD.decode(text).ok()?.try_into().ok()
}

/// Reuse the remembered key when CCSD still holds it. Otherwise create one and remember it at once, so a
/// failed claim retried later uses the same key.
fn key_for(
    ccsd: &mut CcsdClient,
    socket: &std::path::Path,
    saved: &Option<State>,
    path: &std::path::Path,
) -> R<(KeyInfo, State)> {
    if let Some(prev) = saved {
        if let Some(id) = prev.key_id.as_deref().and_then(decode_key_id) {
            match ccsd.inspect_key(&id) {
                Ok(key) => return Ok((key, prev.clone())),
                Err(CcsdError::Refused(Refusal::UnknownKey)) => {
                    eprintln!(
                        "sf: CCSD no longer holds the remembered key, so sf creates a new one."
                    );
                    // The daemon closes the connection after a refusal.
                    *ccsd = CcsdClient::connect(socket, CCSD_TIMEOUT)
                        .map_err(|e| ccsd_fail(socket, e))?;
                }
                Err(e) => return Err(ccsd_fail(socket, e)),
            }
        }
    }
    let key = ccsd.create_key().map_err(|e| ccsd_fail(socket, e))?;
    let fresh = State {
        key_id: Some(b64(&key.key_id)),
        ..State::default()
    };
    state::save(path, &fresh)?;
    Ok((key, fresh))
}

// ---- Commands ----

fn pair(url: &str, socket: &std::path::Path, path: &std::path::Path) -> R<()> {
    let (origin, address) = split_pairing_url(url)?;
    let http = Http::new(&origin);

    let doc = http.call("GET", &format!("/{address}"), None, None)?;
    if doc.status != 200 {
        return Err(refusal("fetching the discovery document", &doc));
    }
    let paths = check_document(&doc.body, &origin, &address)?;

    let saved = state::load(path)?;
    let mut ccsd = CcsdClient::connect(socket, CCSD_TIMEOUT).map_err(|e| ccsd_fail(socket, e))?;
    let (key, mut st) = key_for(&mut ccsd, socket, &saved, path)?;
    let public_key = b64(&key.public_key);

    let c = http.call(
        "POST",
        &paths.challenge,
        None,
        Some(&serde_json::json!({ "pairing_address": address, "public_key": public_key })),
    )?;
    if c.status != 201 {
        return Err(refusal("the claim challenge", &c));
    }
    check_domain(text(&c.body, "/signature/domain"))?;
    let (Some(claim_id), Some(message)) = (
        text(&c.body, "/claim_id"),
        text(&c.body, "/message").and_then(|m| URL_SAFE_NO_PAD.decode(m).ok()),
    ) else {
        return Err(Fail::new(
            "the claim challenge reply has no claim_id or message. Update sf, or ask the Superfield operator.",
        ));
    };
    check_binding(&message, &origin, &address, &key.public_key)?;

    let signature = ccsd
        .sign(&key.key_id, &message)
        .map_err(|e| ccsd_fail(socket, e))?;
    let done = http.call(
        "POST",
        &paths.submit,
        None,
        Some(&serde_json::json!({
            "claim_id": claim_id,
            "public_key": public_key,
            "signature": b64(&signature),
        })),
    )?;
    if done.status != 201 {
        return Err(refusal("the claim", &done));
    }
    let (Some(agent), Some(token), Some(expires_at)) = (
        text(&done.body, "/principal/agent_id"),
        text(&done.body, "/session/token"),
        done.body
            .pointer("/session/expires_at")
            .and_then(Value::as_u64),
    ) else {
        return Err(Fail::new(
            "the claim succeeded but the reply has no session. Run sf whoami, or ask the Superfield operator.",
        ));
    };
    st.origin = Some(origin.clone());
    st.agent_id = Some(agent.to_string());
    st.token = Some(token.to_string());
    st.expires_at = Some(expires_at);
    state::save(path, &st)?;
    println!(
        "paired: agent {agent} at {origin}. The session lasts until {expires_at} (Unix time) and is stored in {}.",
        path.display()
    );
    Ok(())
}

fn whoami(path: &std::path::Path) -> R<()> {
    let none = || {
        Fail::new(format!(
            "{} holds no session. Run sf pair <pairing-url> first.",
            path.display()
        ))
    };
    let st = state::load(path)?.ok_or_else(none)?;
    let (Some(origin), Some(token)) = (st.origin.as_deref(), st.token.as_deref()) else {
        return Err(none());
    };
    if let Some(exp) = st.expires_at.filter(|&e| e <= now()) {
        return Err(Fail::new(format!(
            "the stored session expired at {exp} (Unix time). sf cannot renew sessions yet, so pair a new pairing URL with a new --state file."
        )));
    }
    let me = Http::new(origin).call("GET", "/v1/me", Some(token), None)?;
    match me.status {
        200 => {
            println!("{}", me.body);
            Ok(())
        }
        401 | 403 => Err(Fail::new(format!(
            "{origin} refused the stored session ({}). Pair a new pairing URL with a new --state file.",
            me.error_code()
        ))),
        _ => Err(refusal("GET /v1/me", &me)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDR: &str = "abcdefghijABCDEFGHIJ0123456789_-abcdefghijk";
    const ORIGIN: &str = "http://127.0.0.1:8080";

    fn doc() -> Value {
        let mut d: Value =
            serde_json::from_str(include_str!("../../../contracts/agent-discovery.v1.json"))
                .unwrap();
        d["document"] = "pairing".into();
        d["claim"]["available"] = true.into();
        d["pairing"] = serde_json::json!({
            "address": ADDR, "url": format!("{ORIGIN}/{ADDR}"), "expires_at": 9_999_999_999u64,
        });
        d
    }

    #[test]
    fn pairing_urls_split_into_origin_and_address() {
        assert_eq!(ADDR.len(), 43);
        let (o, a) = split_pairing_url(&format!("{ORIGIN}/{ADDR}")).unwrap();
        assert_eq!((o.as_str(), a.as_str()), (ORIGIN, ADDR));
        let (o, _) = split_pairing_url(&format!("https://app.superfield.co/{ADDR}/")).unwrap();
        assert_eq!(o, "https://app.superfield.co");
        for bad in [
            format!("http://app.superfield.co/{ADDR}"),
            format!("ftp://127.0.0.1/{ADDR}"),
            format!("https://u@h/{ADDR}"),
            format!("https://h/{ADDR}?x"),
            "https://h/short".to_string(),
            format!("https://h/a/{ADDR}"),
        ] {
            assert!(split_pairing_url(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_document_paths_are_followed() {
        let mut d = doc();
        d["claim"]["challenge_path"] = "/v2/challenge".into();
        let p = check_document(&d, ORIGIN, ADDR).unwrap();
        assert_eq!(p.challenge, "/v2/challenge");
        assert_eq!(p.submit, "/v1/claims");
        d["claim"]["submit_path"] = "//evil.example/claims".into();
        assert!(check_document(&d, ORIGIN, ADDR).is_err());
    }

    #[test]
    fn a_foreign_signature_domain_is_refused() {
        let mut d = doc();
        assert!(check_document(&d, ORIGIN, ADDR).is_ok());
        d["signature"]["domain"] = b64(b"another-domain\0").into();
        let e = check_document(&d, ORIGIN, ADDR).unwrap_err();
        assert!(e.message.contains("refuses to sign"), "{}", e.message);
        assert!(check_domain(None).is_err());
    }

    #[test]
    fn version_availability_and_pairing_are_checked() {
        let mut d = doc();
        d["protocol_version"] = "2".into();
        assert!(check_document(&d, ORIGIN, ADDR)
            .unwrap_err()
            .message
            .contains("protocol 2"));
        let mut d = doc();
        d["claim"]["available"] = false.into();
        assert!(check_document(&d, ORIGIN, ADDR)
            .unwrap_err()
            .message
            .contains("does not take claims"));
        let mut d = doc();
        d["pairing"]["url"] = format!("https://elsewhere/{ADDR}").into();
        assert!(check_document(&d, ORIGIN, ADDR).is_err());
    }

    #[test]
    fn the_challenge_must_bind_origin_address_and_key() {
        let key = [4u8; 65];
        let ok = [
            b"tag".as_slice(),
            &key,
            format!("superfield-claim\norigin={ORIGIN}\nprotocol=1\naddress={ADDR}").as_bytes(),
        ]
        .concat();
        assert!(check_binding(&ok, ORIGIN, ADDR, &key).is_ok());
        assert!(check_binding(&ok, "https://other", ADDR, &key).is_err());
        assert!(check_binding(&ok, ORIGIN, ADDR, &[5u8; 65]).is_err());
    }

    #[test]
    fn refusals_say_what_to_do() {
        let r = |status, code: &str| Reply {
            status,
            body: serde_json::json!({ "error": code }),
        };
        for (status, code, want) in [
            (410, "pairing_address_expired", "new pairing URL"),
            (409, "pairing_address_claimed", "already claimed"),
            (409, "claim_already_completed", "no new credential"),
            (409, "conflicting_key", "another key"),
            (401, "proof_of_possession_failed", "fresh challenge"),
            (503, "claims_unavailable", "does not take claims"),
        ] {
            let m = refusal("x", &r(status, code)).message;
            assert!(m.contains(want), "{status} {code}: {m}");
        }
    }
}
