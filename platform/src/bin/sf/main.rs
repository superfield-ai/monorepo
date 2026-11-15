//! `sf`: the Superfield CLI an agent runs to pair with a pairing URL (`platform/docs/onboarding.md`,
//! section 2).
//!
//! ```text
//! sf pair <pairing-url> [--recovery-key PATH] [--ccsd-socket PATH] [--state PATH]
//! sf login [--ccsd-socket PATH] [--state PATH]
//! sf whoami [--ccsd-socket PATH] [--state PATH]
//! sf recover <new-pairing-url> [--ccsd-socket PATH] [--state PATH]
//! sf eligibility [--harness-name N --harness-installation ID --harness-version V] [--payment-instrument TOKEN] [--ccsd-socket PATH] [--state PATH]
//! sf accept-advance [--amount USD] [--ccsd-socket PATH] [--state PATH]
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
//! The first claim also binds the organization's recovery key, in the same step that creates the tenant
//! (`platform/docs/onboarding.md`, "Recovery-key protocol and provisioning"). `--recovery-key PATH` names the
//! owner's P-256 key file. When the file does not exist, `sf pair` creates a new key there, mode 0600. Without the
//! flag the file is `<state file>` with the extension `recovery-key.pem`, beside the session. `sf` signs the
//! recovery key's challenge only when it binds the origin, the protocol, the pairing address, the agent key, and
//! the claim ID, and prints the key's path and fingerprint so the person can move it to offline storage.
//!
//! `sf login` renews the session now, with no new pairing. It fetches the origin's discovery document at
//! `/.well-known/superfield-agent.json`, follows its session paths, and has CCSD sign the session
//! challenge with the stored key. It signs only a challenge that binds the stored origin, the protocol
//! version, the stored agent, and the key.
//!
//! `sf whoami` calls `GET /v1/me` with the stored session and prints the principal. When the stored
//! session has expired it renews first, as `sf login` does, and says so in one line on stderr.
//!
//! `sf recover` moves the stored agent to a new browser's pairing address after the person lost the old
//! browser key (`platform/docs/onboarding.md`, recovery policy). The URL must be on the stored origin. It
//! checks the per-pairing document as `sf pair` does, follows its recovery paths, and has CCSD sign only a
//! challenge that binds the origin, the protocol version, the stored agent, the new address, and the key.
//! Platform then revokes the old address. The agent keeps its ID and key.
//!
//! `sf eligibility` asks Platform for the credit-eligibility decision (`platform/docs/billing.md`, "Anti-Sybil
//! policy"). The development-device key is a second CCSD key, never the agent key. CCSD creates it once, and the
//! state file remembers its ID across re-pairings. `sf` has CCSD sign the device challenge with it, sends the
//! harness details from `--harness-name`, `--harness-installation`, and `--harness-version` (or `SF_HARNESS_NAME`,
//! `SF_HARNESS_INSTALLATION_ID`, `SF_HARNESS_VERSION`), sends the token of the person's verified payment
//! instrument from `--payment-instrument` (or `SF_PAYMENT_INSTRUMENT`) for the payment provider to check, and prints the advance terms or the billing page. It
//! accepts nothing.
//!
//! `sf accept-advance [--amount USD]` takes the advance the last `sf eligibility` offered. It is the only
//! command that sends `"accept": true`. The amount is 0.01 up to the offer and defaults to the whole offer.
//!
//! `sf billing` reads a `402 Payment Required` body on stdin, from any billable call, and prints the one
//! line an agent needs: what is owed, and the billing page URL to give its person, who must open it in the
//! browser they paired with. Any `sf` command that meets a 402 says the same.
//!
//! Every refusal prints one line on stderr that says what happened and what to do next, and exits 1.
//! A usage error exits 2. Nothing printed or stored is key material: CCSD never hands it out.

mod state;
// One private authority the CLI may trust, from `SF_CA_FILE` (`trust.rs`).
#[path = "../../trust.rs"]
mod trust;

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
const USAGE: &str = "usage: sf pair <pairing-url> [--recovery-key PATH] | sf recover <new-pairing-url> | sf agent enroll <pairing-url> --key <RECOVERY-KEY-PATH> --tenant ID | sf agent restore <pairing-url> --key <RECOVERY-KEY-PATH> --tenant ID | sf login | sf whoami | sf eula [--accept | --withdraw | --status] | sf recovery-key <generate|prove|rotate|status> | sf eligibility [--harness-name N --harness-installation ID --harness-version V] [--payment-instrument TOKEN] | sf accept-advance [--amount USD], each with [--ccsd-socket PATH] [--state PATH] | sf billing < 402-body.json";
/// Renew a session this close to its expiry, so a request does not race the clock.
const RENEW_MARGIN_SECS: u64 = 30;
const ORIGIN_DOCUMENT_PATH: &str = "/.well-known/superfield-agent.json";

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
    subcommand: Option<String>,
    url: Option<String>,
    socket: Option<PathBuf>,
    state: Option<PathBuf>,
    harness_name: Option<String>,
    harness_installation: Option<String>,
    harness_version: Option<String>,
    payment_instrument: Option<String>,
    amount: Option<String>,
    key: Option<PathBuf>,
    recovery_key: Option<PathBuf>,
    current_key: Option<PathBuf>,
    new_key: Option<PathBuf>,
    out: Option<PathBuf>,
    origin: Option<String>,
    tenant: Option<String>,
    eula_action: Option<String>,
}

fn parse(args: &[String]) -> R<Args> {
    let mut it = args.iter();
    let command = it.next().ok_or_else(|| Fail::usage(USAGE))?.clone();
    let mut subcommand = None;
    if command == "recovery-key" || command == "agent" {
        subcommand = it.next().cloned();
    }
    let mut out = Args {
        command,
        subcommand,
        url: None,
        socket: None,
        state: None,
        harness_name: None,
        harness_installation: None,
        harness_version: None,
        payment_instrument: None,
        amount: None,
        key: None,
        recovery_key: None,
        current_key: None,
        new_key: None,
        out: None,
        origin: None,
        tenant: None,
        eula_action: None,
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
            "--harness-name" => out.harness_name = Some(value(a)?),
            "--harness-installation" => out.harness_installation = Some(value(a)?),
            "--harness-version" => out.harness_version = Some(value(a)?),
            "--payment-instrument" => out.payment_instrument = Some(value(a)?),
            "--amount" => out.amount = Some(value(a)?),
            "--key" => out.key = Some(value(a)?.into()),
            "--recovery-key" => out.recovery_key = Some(value(a)?.into()),
            "--current-key" => out.current_key = Some(value(a)?.into()),
            "--new-key" => out.new_key = Some(value(a)?.into()),
            "--out" => out.out = Some(value(a)?.into()),
            "--origin" => out.origin = Some(value(a)?),
            "--tenant" => out.tenant = Some(value(a)?),
            "--accept" => out.eula_action = Some("accept".to_string()),
            "--withdraw" => out.eula_action = Some("withdraw".to_string()),
            "--status" => out.eula_action = Some("status".to_string()),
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
            let state_p = state::path(a.state)?;
            let recovery_key = a
                .recovery_key
                .unwrap_or_else(|| state_p.with_extension("recovery-key.pem"));
            pair(&url, &socket, &state_p, &recovery_key)
        }
        "recover" => {
            let url = a.url.ok_or_else(|| {
                Fail::usage(format!("sf recover needs the new pairing URL. {USAGE}"))
            })?;
            let socket = socket_path(a.socket)?;
            recover(&url, &socket, &state::path(a.state)?)
        }
        "agent" => {
            let join = match a.subcommand.as_deref().unwrap_or("") {
                "enroll" => Join::Enroll,
                "restore" => Join::Restore,
                sub => {
                    return Err(Fail::usage(format!(
                        "unknown agent subcommand '{sub}'. Expected enroll or restore. {USAGE}"
                    )))
                }
            };
            let sub = join.action();
            let url = a.url.ok_or_else(|| {
                Fail::usage(format!(
                    "sf agent {sub} needs the new agent's pairing URL. {USAGE}"
                ))
            })?;
            let key = a.key.ok_or_else(|| {
                Fail::usage(format!(
                    "sf agent {sub} needs --key <RECOVERY-KEY-PATH>. {USAGE}"
                ))
            })?;
            let tenant = a.tenant.ok_or_else(|| {
                Fail::usage(format!("sf agent {sub} needs --tenant <ID>. {USAGE}"))
            })?;
            let socket = socket_path(a.socket)?;
            agent_join(join, &url, &key, &tenant, &socket, &state::path(a.state)?)
        }
        "recovery-key" => {
            let sub = a.subcommand.as_deref().unwrap_or("");
            let state_p = state::path(a.state)?;
            match sub {
                "generate" => recovery_key_generate(a.out),
                "provision" => Err(Fail::usage(
                    "sf recovery-key provision is gone: the recovery key is bound at the first claim. Run sf pair <pairing-url> --recovery-key <PATH> for a new organization. A tenant without a recovery key cannot get one.",
                )),
                "prove" => {
                    let key = a
                        .key
                        .ok_or_else(|| Fail::usage("sf recovery-key prove needs --key <PATH>"))?;
                    recovery_key_prove(key, a.origin, a.tenant, a.socket, &state_p)
                }
                "rotate" => {
                    let cur = a.current_key.or(a.key).ok_or_else(|| {
                        Fail::usage(
                            "sf recovery-key rotate needs --current-key <PATH> (or --key)",
                        )
                    })?;
                    let new = a.new_key.ok_or_else(|| {
                        Fail::usage("sf recovery-key rotate needs --new-key <PATH>")
                    })?;
                    recovery_key_rotate(cur, new, a.origin, a.tenant, a.socket, &state_p)
                }
                "revoke" => Err(Fail::usage(
                    "sf recovery-key revoke is gone: a tenant always has exactly one active recovery key. Replace it with sf recovery-key rotate --current-key <PATH> --new-key <PATH>.",
                )),
                "status" => recovery_key_status(a.origin, a.tenant, a.socket, &state_p),
                _ => Err(Fail::usage(format!(
                    "unknown recovery-key subcommand '{sub}'. Expected generate, prove, rotate, or status."
                ))),
            }
        }
        "login" | "whoami" => {
            if let Some(extra) = a.url {
                return Err(Fail::usage(format!("unexpected argument {extra}. {USAGE}")));
            }
            let path = state::path(a.state)?;
            if a.command == "login" {
                login(&socket_path(a.socket)?, &path)
            } else {
                whoami(a.socket, &path)
            }
        }
        "eula" => {
            if let Some(extra) = a.url {
                return Err(Fail::usage(format!("unexpected argument {extra}. {USAGE}")));
            }
            let path = state::path(a.state)?;
            let action = a.eula_action.as_deref().unwrap_or("status");
            eula(a.socket, &path, action)
        }
        "eligibility" | "accept-advance" => {
            if let Some(extra) = a.url {
                return Err(Fail::usage(format!("unexpected argument {extra}. {USAGE}")));
            }
            let path = state::path(a.state)?;
            if a.command == "eligibility" {
                let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
                let harness = Harness {
                    name: a.harness_name.or_else(|| env("SF_HARNESS_NAME")),
                    installation_id: a
                        .harness_installation
                        .or_else(|| env("SF_HARNESS_INSTALLATION_ID")),
                    version: a.harness_version.or_else(|| env("SF_HARNESS_VERSION")),
                };
                let instrument = a
                    .payment_instrument
                    .or_else(|| env("SF_PAYMENT_INSTRUMENT"));
                eligibility(a.socket, &path, &harness, instrument.as_deref())
            } else {
                accept_advance(a.socket, &path, a.amount.as_deref())
            }
        }
        "billing" => {
            let mut body = String::new();
            std::io::Read::read_to_string(
                &mut std::io::Read::take(std::io::stdin(), 65_536),
                &mut body,
            )
            .map_err(|e| {
                Fail::new(format!(
                    "cannot read stdin: {e}. Pipe the 402 body into sf billing."
                ))
            })?;
            let doc: Value = serde_json::from_str(&body).map_err(|_| {
                Fail::usage(
                    "sf billing reads the JSON body of a 402 Payment Required answer on stdin.",
                )
            })?;
            println!("{}", payment_required(&doc)?);
            Ok(())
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
    /// `SF_CA_FILE`, when set, names the one private authority this CLI trusts (`trust.rs`). Unset, it trusts
    /// the public web roots.
    fn new(origin: &str) -> R<Http> {
        // No redirects: a credential is never carried to a place the document did not name.
        let mut builder = ureq::AgentBuilder::new().timeout(HTTP_TIMEOUT).redirects(0);
        if let Some(ca) = std::env::var_os("SF_CA_FILE").filter(|v| !v.is_empty()) {
            let config = trust::client_config(std::path::Path::new(&ca)).map_err(Fail::new)?;
            builder = builder.tls_config(config);
        }
        Ok(Http {
            agent: builder.build(),
            origin: origin.to_string(),
        })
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

/// The checks every discovery document passes: the protocol, its version, the key, the methods named by
/// `methods`, and the signature domain.
fn check_common(doc: &Value, methods: [&str; 2]) -> R<()> {
    if text(doc, "/protocol") != Some(PROTOCOL) {
        return Err(Fail::new(
            "the server did not return a Superfield discovery document. Check the URL.",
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
    for (pointer, want) in [
        ("/key/algorithm", "ES256"),
        ("/key/curve", "P-256"),
        (methods[0], "POST"),
        (methods[1], "POST"),
    ] {
        if text(doc, pointer) != Some(want) {
            return Err(Fail::new(format!(
                "the server asks for {pointer} {}, and sf supports only {want}. Install a matching sf release.",
                text(doc, pointer).unwrap_or("(none)")
            )));
        }
    }
    check_domain(text(doc, "/signature/domain"))
}

/// Check the per-pairing document before any key is touched.
fn check_document(doc: &Value, origin: &str, address: &str) -> R<ClaimPaths> {
    check_pairing_document(doc, origin, address, "claim")
}

/// Check a per-pairing document for one of its operations, `claim` or `recovery`, and return its paths.
fn check_pairing_document(
    doc: &Value,
    origin: &str,
    address: &str,
    section: &str,
) -> R<ClaimPaths> {
    check_common(
        doc,
        [
            &format!("/{section}/challenge_method"),
            &format!("/{section}/submit_method"),
        ],
    )?;
    let url = format!("{origin}/{address}");
    if text(doc, "/pairing/address") != Some(address) || text(doc, "/pairing/url") != Some(&url) {
        return Err(Fail::new(format!(
            "the discovery document names pairing {}, not {url}. Use the pairing URL exactly as the server shows it.",
            text(doc, "/pairing/url").unwrap_or("(none)")
        )));
    }
    if doc.pointer(&format!("/{section}/available")) != Some(&Value::Bool(true)) {
        return Err(claims_unavailable());
    }
    Ok(ClaimPaths {
        challenge: same_origin_path(doc, &format!("/{section}/challenge_path"))?,
        submit: same_origin_path(doc, &format!("/{section}/submit_path"))?,
    })
}

/// Check the origin document before a renewal touches the key. It says claims are unavailable, because
/// the origin cannot know; sessions do not depend on that.
fn check_origin_document(doc: &Value) -> R<ClaimPaths> {
    check_common(doc, ["/session/challenge_method", "/session/submit_method"])?;
    Ok(ClaimPaths {
        challenge: same_origin_path(doc, "/session/challenge_path")?,
        submit: same_origin_path(doc, "/session/submit_path")?,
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

/// What a claim challenge must bind: its kind, the origin sf talks to, the protocol, the address, and the
/// recovery key the claim binds to the new tenant.
fn claim_context(origin: &str, address: &str, recovery_key: &str) -> String {
    format!(
        "superfield-claim\norigin={origin}\nprotocol={PROTOCOL_VERSION}\naddress={address}\nrecovery_key={recovery_key}"
    )
}

/// What the recovery key's challenge at a first claim must bind: its kind, the origin, the protocol, the address,
/// the agent key, and the claim.
fn claim_recovery_context(origin: &str, address: &str, agent_key: &str, claim_id: &str) -> String {
    format!(
        "superfield-recovery-key-claim\norigin={origin}\nprotocol={PROTOCOL_VERSION}\naddress={address}\nagent_key={agent_key}\nclaim={claim_id}"
    )
}

/// What a session challenge must bind: its kind, the stored origin, and the protocol. The challenge store binds the
/// key. Platform names no agent in it, so its open challenge route answers an enrolled key and an unknown one alike;
/// `POST /v1/sessions` says, after the proof, when no agent holds the key.
fn session_context(origin: &str) -> String {
    format!("superfield-session\norigin={origin}\nprotocol={PROTOCOL_VERSION}")
}

/// What a recovery challenge must bind: its kind, the stored origin, the protocol, and the new address. It names
/// no agent, for the same reason as [`session_context`].
fn recovery_context(origin: &str, address: &str) -> String {
    format!("superfield-recovery\norigin={origin}\nprotocol={PROTOCOL_VERSION}\naddress={address}")
}

/// The challenge must carry exactly the context this agent expects, and its key. A claim challenge is
/// therefore never signed as a session challenge, nor the other way round.
fn check_binding(message: &[u8], context: &str, public_key: &[u8], next: &str) -> R<()> {
    let has = |needle: &[u8]| message.windows(needle.len()).any(|w| w == needle);
    if has(context.as_bytes()) && has(public_key) {
        return Ok(());
    }
    Err(Fail::new(format!(
        "the challenge does not bind {} and this key. sf refuses to sign. {next}",
        context.replace('\n', " ")
    )))
}

fn pair_again(why: &str) -> Fail {
    Fail::new(format!(
        "{why} Pair again: ask the person for a new pairing URL and run sf pair with a new --state file."
    ))
}

/// The line for a `402 Payment Required` body: what is owed, and the billing page the agent hands over.
fn payment_required(doc: &Value) -> R<String> {
    let url = text(doc, "/billing_url")
        .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
        .ok_or_else(|| {
            Fail::new("the 402 answer names no billing URL. Ask the Superfield operator.")
        })?;
    let currency = text(doc, "/amount_owed/currency").unwrap_or("");
    let minor = doc
        .pointer("/amount_owed/minor")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let owed = if minor == 0 {
        "Nothing is owed yet, but the balance is used up".to_string()
    } else {
        format!("{}.{:02} {currency} is owed", minor / 100, minor % 100)
    };
    Ok(format!(
        "payment required: {owed}. Give your person this link and ask them to open it in the browser they paired with: {url}"
    ))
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
        (410, "pairing_address_revoked") => "this pairing address was revoked by a recovery. Ask the person to open the Superfield home page again and give you the new pairing URL.".into(),
        (410, _) => "the claim challenge expired before it was answered. Run sf pair again.".into(),
        (404, "unknown_pairing_address") | (404, "") => {
            "the server does not know this pairing address. Check the URL, or ask for a new one.".into()
        }
        (409, "pairing_address_claimed") => "this pairing address is already claimed. If you claimed it, run sf whoami. Otherwise ask the person for a new pairing URL.".into(),
        (409, "claim_already_completed") => format!(
            "this claim already completed for agent {} and no new credential is issued. Run sf whoami with the state file that claimed it.",
            r.body.get("agent_id").and_then(Value::as_str).unwrap_or("(unknown)")
        ),
        // `POST /v1/sessions` says so after the key's proof: no live agent holds this key.
        (404, "unknown_agent") => {
            return pair_again("Platform no longer knows this agent.")
        }
        (409, "conflicting_key") => "another key holds this address, or this key already belongs to another agent. Ask for a new pairing URL and pair with a new --state file.".into(),
        (403, "agent_has_no_tenant") => "this agent has no tenant, and Platform never makes a tenant without a recovery key. Do a fresh first claim: ask the person for a new pairing URL and run sf pair <pairing-url> --recovery-key <PATH> with a new --state file (agent_has_no_tenant).".into(),
        (401, "key_mismatch") => "the recovery key is not the active recovery key of this tenant, or no such tenant exists. Check --tenant and the key path (key_mismatch).".into(),
        (401, "key_superseded") => "this recovery key has been superseded by a newer key (key_superseded).".into(),
        // From the claim challenge (the agent key itself) or, after both proofs, the claim (another agent's key).
        (400, "invalid_recovery_public_key") => "the recovery key is refused: it must be its own P-256 key, never an agent key. Pass another --recovery-key path (invalid_recovery_public_key).".into(),
        (401, "recovery_proof_mismatch") => "Platform refused the recovery key's proof for this claim. Run sf pair again for a fresh challenge (recovery_proof_mismatch).".into(),
        (401, _) => "Platform rejected the proof of possession. Run sf pair again for a fresh challenge. If it repeats, check that ccsd and sf match.".into(),
        (402, _) => {
            return payment_required(&r.body).map_or_else(|f| f, Fail::new);
        }
        (429, _) => "Platform is limiting requests from this network address. Wait a minute and run the command again.".into(),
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
            "the CCSD daemon at {s} refused the request ({r:?}). Check the ccsd log, then try again."
        ),
        CcsdError::Protocol(what) => format!(
            "the CCSD daemon at {s} did not speak protocol v1 ({what}). Install a ccsd that matches this sf."
        ),
        CcsdError::MessageTooLong => format!(
            "the challenge is too long for CCSD at {s} to sign. Ask the Superfield operator."
        ),
        // sf sends key requests only, which the daemon answers with `Error`, never `RuntimeRefused`.
        CcsdError::RuntimeRefused { code, reason } => format!(
            "the CCSD daemon at {s} refused the request (code {code}: {reason}). Check the ccsd log, then try again."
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
    // The device key stays with the device, so a new identity keeps it.
    let fresh = State {
        key_id: Some(b64(&key.key_id)),
        device_key_id: saved.as_ref().and_then(|p| p.device_key_id.clone()),
        ..State::default()
    };
    state::save(path, &fresh)?;
    Ok((key, fresh))
}

// ---- Commands ----

/// The owner's recovery key for a first claim: the key in `path`, or a new one written there with mode 0600.
/// The flag says whether it is new.
fn recovery_key_for_claim(path: &std::path::Path) -> R<(p256::ecdsa::SigningKey, bool)> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok((load_recovery_key(path)?, false)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let key = melt_auth::token::generate_signing_key()
                .map_err(|e| Fail::new(format!("random key generation failed: {e}")))?;
            save_recovery_key(path, &key)?;
            Ok((key, true))
        }
        Err(e) => Err(Fail::new(format!("cannot read {}: {e}", path.display()))),
    }
}

fn pair(
    url: &str,
    socket: &std::path::Path,
    path: &std::path::Path,
    recovery_path: &std::path::Path,
) -> R<()> {
    let (origin, address) = split_pairing_url(url)?;
    let http = Http::new(&origin)?;

    let doc = http.call("GET", &format!("/{address}"), None, None)?;
    if doc.status != 200 {
        return Err(refusal("fetching the discovery document", &doc));
    }
    let paths = check_document(&doc.body, &origin, &address)?;

    let saved = state::load(path)?;
    let mut ccsd = CcsdClient::connect(socket, CCSD_TIMEOUT).map_err(|e| ccsd_fail(socket, e))?;
    let (key, mut st) = key_for(&mut ccsd, socket, &saved, path)?;
    let public_key = b64(&key.public_key);
    // The recovery key exists on disk before the claim is sent, so a claim that succeeds never loses it.
    let (recovery, created) = recovery_key_for_claim(recovery_path)?;
    let recovery_raw = recovery
        .verifying_key()
        .to_sec1_point(false)
        .as_bytes()
        .to_vec();
    let recovery_public = b64(&recovery_raw);

    let c = http.call(
        "POST",
        &paths.challenge,
        None,
        Some(&serde_json::json!({
            "pairing_address": address,
            "public_key": public_key,
            "recovery_public_key": recovery_public,
        })),
    )?;
    if c.status != 201 {
        return Err(refusal("the claim challenge", &c));
    }
    check_domain(text(&c.body, "/signature/domain"))?;
    let (Some(claim_id), Some(message), Some(recovery_id), Some(recovery_message)) = (
        text(&c.body, "/claim_id"),
        text(&c.body, "/message").and_then(|m| URL_SAFE_NO_PAD.decode(m).ok()),
        text(&c.body, "/recovery_challenge/challenge_id"),
        text(&c.body, "/recovery_challenge/message").and_then(|m| URL_SAFE_NO_PAD.decode(m).ok()),
    ) else {
        return Err(Fail::new(
            "the claim challenge reply has no claim_id, message, or recovery_challenge. Update sf, or ask the Superfield operator.",
        ));
    };
    check_binding(
        &message,
        &claim_context(&origin, &address, &recovery_public),
        &key.public_key,
        "Ask for a new pairing URL.",
    )?;
    check_binding(
        &recovery_message,
        &claim_recovery_context(&origin, &address, &public_key, claim_id),
        &recovery_raw,
        "Ask for a new pairing URL.",
    )?;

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
            "recovery_proof": {
                "challenge_id": recovery_id,
                "public_key": recovery_public,
                "signature": sign_with_recovery_key(&recovery, &recovery_message),
            },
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
    println!(
        "recovery key: {} ({}, fingerprint {}). It is the organization's owner authority and its only way back after every agent key is lost. Move it to offline storage the agent cannot read.",
        recovery_path.display(),
        if created { "new" } else { "given" },
        fingerprint(&recovery_raw),
    );
    Ok(())
}

/// Renew the session by proving possession of the stored CCSD key. No new pairing is needed.
fn renew(socket: &std::path::Path, path: &std::path::Path, mut st: State) -> R<State> {
    let (Some(origin), Some(agent), Some(key_id)) = (
        st.origin.clone(),
        st.agent_id.clone(),
        st.key_id.as_deref().and_then(decode_key_id),
    ) else {
        return Err(Fail::new(format!(
            "{} holds no claimed agent to renew. Run sf pair <pairing-url> first.",
            path.display()
        )));
    };
    let http = Http::new(&origin)?;
    let doc = http.call("GET", ORIGIN_DOCUMENT_PATH, None, None)?;
    if doc.status != 200 {
        return Err(refusal("fetching the discovery document", &doc));
    }
    let paths = check_origin_document(&doc.body)?;

    let mut ccsd = CcsdClient::connect(socket, CCSD_TIMEOUT).map_err(|e| ccsd_fail(socket, e))?;
    let key = match ccsd.inspect_key(&key_id) {
        Ok(k) => k,
        Err(CcsdError::Refused(Refusal::UnknownKey)) => {
            return Err(pair_again(&format!(
                "the CCSD daemon at {} no longer holds the key of agent {agent}, so the session cannot be renewed.",
                socket.display()
            )))
        }
        Err(e) => return Err(ccsd_fail(socket, e)),
    };
    let public_key = b64(&key.public_key);

    let c = http.call(
        "POST",
        &paths.challenge,
        None,
        Some(&serde_json::json!({ "public_key": public_key })),
    )?;
    if c.status != 201 {
        return Err(refusal("the session challenge", &c));
    }
    check_domain(text(&c.body, "/signature/domain"))?;
    let (Some(challenge_id), Some(message)) = (
        text(&c.body, "/challenge_id"),
        text(&c.body, "/message").and_then(|m| URL_SAFE_NO_PAD.decode(m).ok()),
    ) else {
        return Err(Fail::new(
            "the session challenge reply has no challenge_id or message. Update sf, or ask the Superfield operator.",
        ));
    };
    check_binding(
        &message,
        &session_context(&origin),
        &key.public_key,
        "Check that the state file names the right origin.",
    )?;

    let signature = ccsd
        .sign(&key.key_id, &message)
        .map_err(|e| ccsd_fail(socket, e))?;
    let done = http.call(
        "POST",
        &paths.submit,
        None,
        Some(&serde_json::json!({
            "challenge_id": challenge_id,
            "public_key": public_key,
            "signature": b64(&signature),
        })),
    )?;
    match done.status {
        201 => {}
        401 => return Err(Fail::new(
            "Platform rejected the session proof. Run sf login again for a fresh challenge. If it repeats, check that ccsd and sf match.",
        )),
        410 => return Err(Fail::new(
            "the session challenge expired before it was answered. Run sf login again.",
        )),
        _ => return Err(refusal("the session", &done)),
    }
    let (Some(token), Some(expires_at)) = (
        text(&done.body, "/session/token"),
        done.body
            .pointer("/session/expires_at")
            .and_then(Value::as_u64),
    ) else {
        return Err(Fail::new(
            "the session reply has no session. Run sf login again, or ask the Superfield operator.",
        ));
    };
    if text(&done.body, "/principal/agent_id") != Some(agent.as_str()) {
        return Err(Fail::new(format!(
            "Platform answered for another agent than {agent}. sf keeps the old state. Ask the Superfield operator."
        )));
    }
    st.token = Some(token.to_string());
    st.expires_at = Some(expires_at);
    state::save(path, &st)?;
    Ok(st)
}

/// Move the stored agent to a new browser's pairing address, proving possession of its CCSD key.
fn recover(url: &str, socket: &std::path::Path, path: &std::path::Path) -> R<()> {
    let st = load_session(path)?;
    let (Some(origin), Some(agent), Some(key_id)) = (
        st.origin.clone(),
        st.agent_id.clone(),
        st.key_id.as_deref().and_then(decode_key_id),
    ) else {
        return Err(Fail::new(format!(
            "{} holds no claimed agent to recover with. Run sf pair <pairing-url> first.",
            path.display()
        )));
    };
    let (url_origin, address) = split_pairing_url(url)?;
    if url_origin != origin {
        return Err(Fail::new(format!(
            "the pairing URL is on {url_origin}, but this agent is enrolled at {origin}. Use a pairing URL from {origin}, or pass the --state file of an agent enrolled there."
        )));
    }
    let http = Http::new(&origin)?;
    let doc = http.call("GET", &format!("/{address}"), None, None)?;
    if doc.status != 200 {
        return Err(refusal("fetching the discovery document", &doc));
    }
    let paths = check_pairing_document(&doc.body, &origin, &address, "recovery")?;

    let mut ccsd = CcsdClient::connect(socket, CCSD_TIMEOUT).map_err(|e| ccsd_fail(socket, e))?;
    let key = match ccsd.inspect_key(&key_id) {
        Ok(k) => k,
        Err(CcsdError::Refused(Refusal::UnknownKey)) => {
            return Err(pair_again(&format!(
            "the CCSD daemon at {} no longer holds the key of agent {agent}, so it cannot recover.",
            socket.display()
        )))
        }
        Err(e) => return Err(ccsd_fail(socket, e)),
    };
    let public_key = b64(&key.public_key);

    let c = http.call(
        "POST",
        &paths.challenge,
        None,
        Some(&serde_json::json!({ "public_key": public_key, "pairing_address": address })),
    )?;
    if c.status != 201 {
        return Err(refusal("the recovery challenge", &c));
    }
    check_domain(text(&c.body, "/signature/domain"))?;
    let (Some(challenge_id), Some(message)) = (
        text(&c.body, "/challenge_id"),
        text(&c.body, "/message").and_then(|m| URL_SAFE_NO_PAD.decode(m).ok()),
    ) else {
        return Err(Fail::new(
            "the recovery challenge reply has no challenge_id or message. Update sf, or ask the Superfield operator.",
        ));
    };
    check_binding(
        &message,
        &recovery_context(&origin, &address),
        &key.public_key,
        "Check that the state file names the right origin.",
    )?;

    let signature = ccsd
        .sign(&key.key_id, &message)
        .map_err(|e| ccsd_fail(socket, e))?;
    let done = http.call(
        "POST",
        &paths.submit,
        None,
        Some(&serde_json::json!({
            "challenge_id": challenge_id,
            "public_key": public_key,
            "signature": b64(&signature),
        })),
    )?;
    match (done.status, done.error_code()) {
        (200, _) => {}
        (409, "recovery_already_completed") => {
            return Err(Fail::new(format!(
                "this recovery already completed, and nothing changed. Agent {agent} pairs at {}. Run sf whoami.",
                text(&done.body, "/pairing_address").unwrap_or("(unknown)")
            )))
        }
        (401, _) => return Err(Fail::new(
            "Platform rejected the recovery proof. Run sf recover again for a fresh challenge. If it repeats, check that ccsd and sf match.",
        )),
        (410, "expired") => return Err(Fail::new(
            "the recovery challenge expired before it was answered, or the new address expired. Run sf recover again, or ask for a new pairing URL.",
        )),
        _ => return Err(refusal("the recovery", &done)),
    }
    if text(&done.body, "/principal/agent_id") != Some(agent.as_str())
        || text(&done.body, "/pairing_address") != Some(address.as_str())
    {
        return Err(Fail::new(format!(
            "Platform answered for another agent or address than {agent} at {address}. Run sf whoami, and ask the Superfield operator."
        )));
    }
    println!(
        "recovered: agent {agent} now pairs at {origin}/{address}. The old address {} is revoked.",
        text(&done.body, "/revoked_address").unwrap_or("(unknown)")
    );
    Ok(())
}

fn load_session(path: &std::path::Path) -> R<State> {
    state::load(path)?.ok_or_else(|| {
        Fail::new(format!(
            "{} holds no session. Run sf pair <pairing-url> first.",
            path.display()
        ))
    })
}

fn login(socket: &std::path::Path, path: &std::path::Path) -> R<()> {
    let st = renew(socket, path, load_session(path)?)?;
    println!(
        "renewed: agent {} at {}. The session lasts until {} (Unix time) and is stored in {}.",
        st.agent_id.as_deref().unwrap_or(""),
        st.origin.as_deref().unwrap_or(""),
        st.expires_at.unwrap_or(0),
        path.display()
    );
    Ok(())
}

/// The stored session, renewed through CCSD when it has expired or is about to.
fn live_session(socket: Option<PathBuf>, path: &std::path::Path) -> R<State> {
    let mut st = load_session(path)?;
    if st.token.is_none() || st.agent_id.is_none() {
        return Err(Fail::new(format!(
            "{} holds no session. Run sf pair <pairing-url> first.",
            path.display()
        )));
    }
    if let Some(exp) = st.expires_at.filter(|&e| e <= now() + RENEW_MARGIN_SECS) {
        let socket = socket_path(socket).map_err(|f| Fail {
            message: format!(
                "the stored session expired at {exp} (Unix time), and renewing it needs CCSD. {}",
                f.message
            ),
            code: f.code,
        })?;
        st = renew(&socket, path, st).map_err(|f| Fail {
            message: format!(
                "the stored session expired at {exp} (Unix time), and renewal failed: {}",
                f.message
            ),
            code: f.code,
        })?;
        eprintln!(
            "sf: the stored session expired at {exp} (Unix time), so sf renewed it with the CCSD key until {}.",
            st.expires_at.unwrap_or(0)
        );
    }
    Ok(st)
}

fn fingerprint(raw: &[u8]) -> String {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    h.update(raw);
    URL_SAFE_NO_PAD.encode(h.finalize())
}

fn load_recovery_key(path: &std::path::Path) -> R<p256::ecdsa::SigningKey> {
    use p256::pkcs8::DecodePrivateKey;
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)
        .map_err(|e| Fail::new(format!("cannot read {}: {e}", path.display())))?
        .permissions()
        .mode()
        & 0o777;
    if mode & 0o077 != 0 {
        return Err(Fail::new(format!(
            "{} is readable by group or others (mode {mode:o}); run chmod 600 on it",
            path.display()
        )));
    }
    let content = std::fs::read(path)
        .map_err(|e| Fail::new(format!("cannot read {}: {e}", path.display())))?;
    if let Ok(s) = std::str::from_utf8(&content) {
        if let Ok(k) = p256::ecdsa::SigningKey::from_pkcs8_pem(s) {
            return Ok(k);
        }
        if let Ok(sec) = p256::SecretKey::from_sec1_pem(s) {
            return Ok(p256::ecdsa::SigningKey::from(sec));
        }
        let trimmed = s.trim();
        if let Ok(bytes) = URL_SAFE_NO_PAD.decode(trimmed) {
            if let Ok(k) = p256::ecdsa::SigningKey::from_slice(&bytes) {
                return Ok(k);
            }
        }
        if let Ok(bytes) = hex::decode(trimmed) {
            if let Ok(k) = p256::ecdsa::SigningKey::from_slice(&bytes) {
                return Ok(k);
            }
        }
    }
    if let Ok(k) = p256::ecdsa::SigningKey::from_slice(&content) {
        return Ok(k);
    }
    Err(Fail::new(format!(
        "{} is not a valid P-256 private key file (expected PKCS#8 PEM, SEC1 PEM, or 32-byte secret)",
        path.display()
    )))
}

fn save_recovery_key(path: &std::path::Path, key: &p256::ecdsa::SigningKey) -> R<()> {
    use p256::pkcs8::EncodePrivateKey;
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let pem = key
        .to_pkcs8_pem(p256::pkcs8::LineEnding::LF)
        .map_err(|e| Fail::new(format!("failed to encode recovery key: {e}")))?;
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| Fail::new(format!("cannot write {}: {e}", tmp.display())))?;
    f.set_permissions(std::fs::Permissions::from_mode(0o600))
        .and_then(|()| f.write_all(pem.as_bytes()))
        .and_then(|()| f.sync_all())
        .map_err(|e| Fail::new(format!("cannot write {}: {e}", tmp.display())))?;
    std::fs::rename(&tmp, path)
        .map_err(|e| Fail::new(format!("cannot save {}: {e}", path.display())))?;
    Ok(())
}

fn sign_with_recovery_key(key: &p256::ecdsa::SigningKey, message: &[u8]) -> String {
    use p256::ecdsa::signature::Signer;
    let mut bytes = Vec::with_capacity(SIGN_DOMAIN.len() + message.len());
    bytes.extend_from_slice(SIGN_DOMAIN);
    bytes.extend_from_slice(message);
    let sig: p256::ecdsa::Signature = key.sign(&bytes);
    let low = sig.normalize_s();
    URL_SAFE_NO_PAD.encode(low.to_bytes())
}

fn resolve_origin_and_tenant(
    flag_origin: Option<String>,
    flag_tenant: Option<String>,
    socket: Option<PathBuf>,
    state_path: &std::path::Path,
) -> R<(String, String)> {
    if let (Some(o), Some(t)) = (flag_origin.clone(), flag_tenant.clone()) {
        return Ok((o, t));
    }
    let st = live_session(socket, state_path)?;
    let origin = flag_origin
        .or(st.origin)
        .ok_or_else(|| Fail::new("session holds no origin. Run sf pair first or pass --origin."))?;
    if let Some(t) = flag_tenant {
        return Ok((origin, t));
    }
    let token = st
        .token
        .ok_or_else(|| Fail::new("session holds no token. Run sf pair first."))?;
    let me = Http::new(&origin)?.call("GET", "/v1/me", Some(&token), None)?;
    if me.status != 200 {
        return Err(Fail::new(format!(
            "cannot get tenant from {origin} (status {}). Run sf login or pass --tenant.",
            me.status
        )));
    }
    let tenant_id = me
        .body
        .get("tenant_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Fail::new("agent has no tenant assigned yet"))?
        .to_string();
    Ok((origin, tenant_id))
}

fn recovery_key_generate(out_path: Option<PathBuf>) -> R<()> {
    let path = out_path.unwrap_or_else(|| PathBuf::from("recovery.key"));
    let key = melt_auth::token::generate_signing_key()
        .map_err(|e| Fail::new(format!("random key generation failed: {e}")))?;
    save_recovery_key(&path, &key)?;
    let public = b64(key.verifying_key().to_sec1_point(false).as_bytes());
    let raw = URL_SAFE_NO_PAD.decode(&public).unwrap();
    let fp = fingerprint(&raw);
    println!("recovery key generated: {}", path.display());
    println!("public key: {public}");
    println!("fingerprint: {fp}");
    println!(
        "Store this file in secure offline storage. It is the organization's recovery authority."
    );
    Ok(())
}

fn recovery_key_prove(
    key_path: PathBuf,
    flag_origin: Option<String>,
    flag_tenant: Option<String>,
    socket: Option<PathBuf>,
    state_path: &std::path::Path,
) -> R<()> {
    let key = load_recovery_key(&key_path)?;
    let (origin, tenant_id) =
        resolve_origin_and_tenant(flag_origin, flag_tenant, socket, state_path)?;
    let public_key = b64(key.verifying_key().to_sec1_point(false).as_bytes());
    let raw = URL_SAFE_NO_PAD.decode(&public_key).unwrap();
    let fp = fingerprint(&raw);

    let http = Http::new(&origin)?;
    let challenge_req = serde_json::json!({
        "tenant_id": tenant_id,
        "action": "prove",
        "public_key": public_key,
    });
    let c = http.call(
        "POST",
        "/v1/recovery-keys/challenges",
        None,
        Some(&challenge_req),
    )?;
    if c.status != 201 {
        return Err(refusal("POST /v1/recovery-keys/challenges", &c));
    }
    let challenge_id = c
        .body
        .get("challenge_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Fail::new("challenge missing challenge_id"))?;
    let msg_b64 = c
        .body
        .get("message")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Fail::new("challenge missing message"))?;
    let message = URL_SAFE_NO_PAD
        .decode(msg_b64)
        .map_err(|_| Fail::new("invalid message base64url"))?;

    let signature = sign_with_recovery_key(&key, &message);
    let submit_req = serde_json::json!({
        "challenge_id": challenge_id,
        "public_key": public_key,
        "signature": signature,
    });
    let res = http.call("POST", "/v1/recovery-keys", None, Some(&submit_req))?;
    if res.status != 200 {
        return Err(refusal("POST /v1/recovery-keys", &res));
    }
    println!("ownership proved: tenant {tenant_id} verified with recovery key {fp}");
    Ok(())
}

fn recovery_key_rotate(
    current_key_path: PathBuf,
    new_key_path: PathBuf,
    flag_origin: Option<String>,
    flag_tenant: Option<String>,
    socket: Option<PathBuf>,
    state_path: &std::path::Path,
) -> R<()> {
    let current_key = load_recovery_key(&current_key_path)?;
    let new_key = load_recovery_key(&new_key_path)?;
    let (origin, tenant_id) =
        resolve_origin_and_tenant(flag_origin, flag_tenant, socket, state_path)?;

    let current_public = b64(current_key.verifying_key().to_sec1_point(false).as_bytes());
    let new_public = b64(new_key.verifying_key().to_sec1_point(false).as_bytes());
    let new_raw = URL_SAFE_NO_PAD.decode(&new_public).unwrap();
    let new_fp = fingerprint(&new_raw);

    let http = Http::new(&origin)?;
    let challenge_req = serde_json::json!({
        "tenant_id": tenant_id,
        "action": "rotate",
        "public_key": current_public,
        "target_public_key": new_public,
    });
    let c = http.call(
        "POST",
        "/v1/recovery-keys/challenges",
        None,
        Some(&challenge_req),
    )?;
    if c.status != 201 {
        return Err(refusal("POST /v1/recovery-keys/challenges", &c));
    }
    let challenge_id = c
        .body
        .get("challenge_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Fail::new("challenge missing challenge_id"))?;
    let msg_b64 = c
        .body
        .get("message")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Fail::new("challenge missing message"))?;
    let message = URL_SAFE_NO_PAD
        .decode(msg_b64)
        .map_err(|_| Fail::new("invalid message base64url"))?;

    let signature = sign_with_recovery_key(&current_key, &message);
    let submit_req = serde_json::json!({
        "challenge_id": challenge_id,
        "public_key": current_public,
        "signature": signature,
    });
    let res = http.call("POST", "/v1/recovery-keys", None, Some(&submit_req))?;
    if res.status != 200 {
        return Err(refusal("POST /v1/recovery-keys", &res));
    }
    println!(
        "recovery key rotated: old key superseded, tenant {tenant_id} now active with key {new_fp}"
    );
    Ok(())
}

/// The tenant's recovery-key status, from `GET /v1/me` with this agent's session: Platform has no open status route,
/// so only a member of the tenant reads it. `--tenant`, when given, must be this agent's own tenant.
fn recovery_key_status(
    flag_origin: Option<String>,
    flag_tenant: Option<String>,
    socket: Option<PathBuf>,
    state_path: &std::path::Path,
) -> R<()> {
    let st = live_session(socket, state_path)?;
    let origin = flag_origin
        .or(st.origin)
        .ok_or_else(|| Fail::new("session holds no origin. Run sf pair first or pass --origin."))?;
    let token = st
        .token
        .ok_or_else(|| Fail::new("session holds no token. Run sf pair first."))?;
    let me = Http::new(&origin)?.call("GET", "/v1/me", Some(&token), None)?;
    if me.status != 200 {
        return Err(refusal("GET /v1/me", &me));
    }
    let tenant_id = text(&me.body, "/tenant_id")
        .ok_or_else(|| Fail::new("agent has no tenant assigned yet"))?
        .to_string();
    if flag_tenant.is_some_and(|t| t != tenant_id) {
        return Err(Fail::new(format!(
            "this agent belongs to tenant {tenant_id}, and sf reads the recovery-key status of its own tenant only. Drop --tenant, or use the state file of an agent in that tenant."
        )));
    }
    let ready = me
        .body
        .get("recovery_ready")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut status = serde_json::json!({
        "tenant_id": tenant_id,
        "recovery_ready": ready,
        "status": if ready { "active" } else { "none" },
    });
    if let Some(fp) = text(&me.body, "/recovery_key_fingerprint") {
        status["active_key_fingerprint"] = fp.into();
    }
    println!("{status}");
    Ok(())
}

/// How a new agent joins a tenant: beside its agents (`sf agent enroll`), or in place of all of them after every
/// agent key is lost (`sf agent restore`, `platform/docs/onboarding.md`, "Recovery after losing every agent key").
#[derive(Clone, Copy, PartialEq, Eq)]
enum Join {
    Enroll,
    Restore,
}

impl Join {
    /// The recovery-key action that approves it, and the `sf agent` subcommand.
    fn action(self) -> &'static str {
        match self {
            Join::Enroll => "enroll",
            Join::Restore => "restore",
        }
    }

    /// The new agent's challenge route, and the route that takes both proofs.
    fn paths(self) -> (&'static str, &'static str) {
        match self {
            Join::Enroll => ("/v1/agent-enrollments/challenges", "/v1/agent-enrollments"),
            Join::Restore => (
                "/v1/organization-restores/challenges",
                "/v1/organization-restores",
            ),
        }
    }

    /// The first line of the new agent's challenge context.
    fn agent_domain(self) -> &'static str {
        match self {
            Join::Enroll => "superfield-agent-enroll",
            Join::Restore => "superfield-organization-restore",
        }
    }
}

/// What an owner's approval must bind: the action, the origin, the protocol, the tenant, and the new agent's key.
fn approval_context(join: Join, origin: &str, tenant: &str, new_key: &str) -> String {
    format!(
        "superfield-recovery-key-{}\norigin={origin}\nprotocol={PROTOCOL_VERSION}\ntenant={tenant}\nnew_key={new_key}",
        join.action()
    )
}

/// What a new agent's challenge must bind: its purpose, the origin, the protocol, the tenant, and the address.
fn join_agent_context(join: Join, origin: &str, tenant: &str, address: &str) -> String {
    format!(
        "{}\norigin={origin}\nprotocol={PROTOCOL_VERSION}\ntenant={tenant}\naddress={address}",
        join.agent_domain()
    )
}

/// Enroll this machine's CCSD key as an agent of `tenant`, bound to the pairing URL a browser made. The owner runs
/// it here with the recovery key: the recovery key approves this agent's exact key, and CCSD proves possession of
/// it. The new agent gets a member session. The recovery key stays with the owner.
///
/// `Join::Restore` is the same two proofs after every agent key of the tenant is lost. Platform then retires every
/// other agent of the tenant, and the pairing address each held, in the transaction that adds this one.
fn agent_join(
    join: Join,
    url: &str,
    key_path: &std::path::Path,
    tenant: &str,
    socket: &std::path::Path,
    path: &std::path::Path,
) -> R<()> {
    let sub = join.action();
    let (challenge_path, submit_path) = join.paths();
    let recovery_key = load_recovery_key(key_path)?;
    let owner_raw = recovery_key.verifying_key().to_sec1_point(false);
    let owner_public = b64(owner_raw.as_bytes());
    let (origin, address) = split_pairing_url(url)?;
    let http = Http::new(&origin)?;

    let doc = http.call("GET", &format!("/{address}"), None, None)?;
    if doc.status != 200 {
        return Err(refusal("fetching the discovery document", &doc));
    }
    check_document(&doc.body, &origin, &address)?;

    let saved = state::load(path)?;
    if let Some(agent) = saved.as_ref().and_then(|s| s.agent_id.as_deref()) {
        return Err(Fail::usage(format!(
            "{} already holds agent {agent}. Run sf agent {sub} with a new --state file.",
            path.display()
        )));
    }
    let mut ccsd = CcsdClient::connect(socket, CCSD_TIMEOUT).map_err(|e| ccsd_fail(socket, e))?;
    let (key, mut st) = key_for(&mut ccsd, socket, &saved, path)?;
    let agent_public = b64(&key.public_key);

    // The owner's approval of this exact key.
    let a = http.call(
        "POST",
        "/v1/recovery-keys/challenges",
        None,
        Some(&serde_json::json!({
            "tenant_id": tenant,
            "action": sub,
            "public_key": owner_public,
            "target_public_key": agent_public,
        })),
    )?;
    if a.status != 201 {
        return Err(refusal(
            &format!("the owner's {sub} approval challenge"),
            &a,
        ));
    }
    check_domain(text(&a.body, "/signature/domain"))?;
    let (Some(approval_id), Some(approval)) = (
        text(&a.body, "/challenge_id"),
        text(&a.body, "/message").and_then(|m| URL_SAFE_NO_PAD.decode(m).ok()),
    ) else {
        return Err(Fail::new(
            "the approval challenge reply has no challenge_id or message. Update sf, or ask the Superfield operator.",
        ));
    };
    check_binding(
        &approval,
        &approval_context(join, &origin, tenant, &agent_public),
        owner_raw.as_bytes(),
        &format!("Run sf agent {sub} again."),
    )?;
    let owner_signature = sign_with_recovery_key(&recovery_key, &approval);

    // The new agent's proof of its key, bound to the tenant and the pairing address.
    let c = http.call(
        "POST",
        challenge_path,
        None,
        Some(&serde_json::json!({
            "tenant_id": tenant,
            "pairing_address": address,
            "public_key": agent_public,
        })),
    )?;
    if c.status != 201 {
        return Err(refusal(&format!("the {sub} challenge"), &c));
    }
    check_domain(text(&c.body, "/signature/domain"))?;
    let (Some(challenge_id), Some(message)) = (
        text(&c.body, "/challenge_id"),
        text(&c.body, "/message").and_then(|m| URL_SAFE_NO_PAD.decode(m).ok()),
    ) else {
        return Err(Fail::new(
            "the agent challenge reply has no challenge_id or message. Update sf, or ask the Superfield operator.",
        ));
    };
    check_binding(
        &message,
        &join_agent_context(join, &origin, tenant, &address),
        &key.public_key,
        "Ask for a new pairing URL.",
    )?;
    let agent_signature = ccsd
        .sign(&key.key_id, &message)
        .map_err(|e| ccsd_fail(socket, e))?;

    let done = http.call(
        "POST",
        submit_path,
        None,
        Some(&serde_json::json!({
            "tenant_id": tenant,
            "owner_proof": {
                "challenge_id": approval_id,
                "public_key": owner_public,
                "signature": owner_signature,
            },
            "agent_proof": {
                "id": challenge_id,
                "public_key": agent_public,
                "signature": b64(&agent_signature),
            },
        })),
    )?;
    if done.status != 201 {
        return Err(refusal(&format!("the {sub}"), &done));
    }
    let (Some(agent), Some(token), Some(expires_at)) = (
        text(&done.body, "/principal/agent_id"),
        text(&done.body, "/session/token"),
        done.body
            .pointer("/session/expires_at")
            .and_then(Value::as_u64),
    ) else {
        return Err(Fail::new(
            "the reply has no session. Run sf whoami, or ask the Superfield operator.",
        ));
    };
    st.origin = Some(origin.clone());
    st.agent_id = Some(agent.to_string());
    st.token = Some(token.to_string());
    st.expires_at = Some(expires_at);
    state::save(path, &st)?;
    let verb = match join {
        Join::Enroll => "enrolled",
        Join::Restore => "restored",
    };
    println!(
        "{verb}: agent {agent} in tenant {tenant} at {origin}. The session lasts until {expires_at} (Unix time) and is stored in {}.",
        path.display()
    );
    if join == Join::Restore {
        let retired = done
            .body
            .get("retired_agents")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .unwrap_or_default();
        println!("retired agents: {retired}");
    }
    Ok(())
}

fn whoami(socket: Option<PathBuf>, path: &std::path::Path) -> R<()> {
    let st = live_session(socket, path)?;
    let (Some(origin), Some(token)) = (st.origin.as_deref(), st.token.as_deref()) else {
        return Err(Fail::new(format!(
            "{} holds no session. Run sf pair <pairing-url> first.",
            path.display()
        )));
    };
    let me = Http::new(origin)?.call("GET", "/v1/me", Some(token), None)?;
    match me.status {
        200 => {
            println!("{}", me.body);
            Ok(())
        }
        401 | 403 => Err(Fail::new(format!(
            "{origin} refused the stored session ({}). Run sf login to renew it.",
            me.error_code()
        ))),
        404 if me.error_code() == "unknown_agent" => {
            Err(pair_again("Platform no longer knows this agent."))
        }
        _ => Err(refusal("GET /v1/me", &me)),
    }
}

fn eula(socket: Option<PathBuf>, path: &std::path::Path, action: &str) -> R<()> {
    let st = live_session(socket, path)?;
    let (Some(origin), Some(token)) = (st.origin.as_deref(), st.token.as_deref()) else {
        return Err(Fail::new(format!(
            "{} holds no session. Run sf pair <pairing-url> first.",
            path.display()
        )));
    };
    let http = Http::new(origin)?;
    let res = match action {
        "accept" => http.call(
            "POST",
            "/v1/eula/accept",
            Some(token),
            Some(&serde_json::json!({})),
        )?,
        "withdraw" => http.call(
            "POST",
            "/v1/eula/withdraw",
            Some(token),
            Some(&serde_json::json!({})),
        )?,
        _ => http.call("GET", "/v1/eula/rights", Some(token), None)?,
    };
    match res.status {
        200 | 201 => {
            println!("{}", res.body);
            Ok(())
        }
        401 | 403 => Err(Fail::new(format!(
            "{origin} refused the stored session ({}). Run sf login to renew it.",
            res.error_code()
        ))),
        _ => Err(refusal("EULA operation", &res)),
    }
}

// ---- Credit eligibility ----

/// What the harness reports about itself. A part left out makes that signal missing.
struct Harness {
    name: Option<String>,
    installation_id: Option<String>,
    version: Option<String>,
}

impl Harness {
    fn json(&self) -> Option<Value> {
        Some(serde_json::json!({
            "name": self.name.as_deref()?,
            "installation_id": self.installation_id.as_deref()?,
            "version": self.version.as_deref()?,
        }))
    }
}

/// What a device challenge must bind: its kind, the stored origin, the protocol, and the stored agent.
fn device_context(origin: &str, agent: &str) -> String {
    format!("superfield-device\norigin={origin}\nprotocol={PROTOCOL_VERSION}\nagent={agent}")
}

/// The CCSD key that stands for this development device. It is created once, remembered at once, and is
/// never the agent key.
fn device_key(
    ccsd: &mut CcsdClient,
    socket: &std::path::Path,
    st: &mut State,
    path: &std::path::Path,
) -> R<KeyInfo> {
    if let Some(id) = st.device_key_id.as_deref().and_then(decode_key_id) {
        match ccsd.inspect_key(&id) {
            Ok(key) => return Ok(key),
            Err(CcsdError::Refused(Refusal::UnknownKey)) => {
                eprintln!(
                    "sf: CCSD no longer holds the device key, so sf creates a new one. Credit scores this device as new."
                );
                *ccsd =
                    CcsdClient::connect(socket, CCSD_TIMEOUT).map_err(|e| ccsd_fail(socket, e))?;
            }
            Err(e) => return Err(ccsd_fail(socket, e)),
        }
    }
    let key = ccsd.create_key().map_err(|e| ccsd_fail(socket, e))?;
    if st.key_id.as_deref().and_then(decode_key_id) == Some(key.key_id) {
        return Err(Fail::new(
            "CCSD returned the agent key as the device key. sf refuses to use it. Ask the Superfield operator.",
        ));
    }
    st.device_key_id = Some(b64(&key.key_id));
    state::save(path, st)?;
    Ok(key)
}

/// `1000` as `10.00`.
fn money(minor: u64) -> String {
    format!("{}.{:02}", minor / 100, minor % 100)
}

/// `10`, `10.5`, or `10.00` as minor units, or `None` when it is not an amount.
fn parse_amount(text: &str) -> Option<u64> {
    let (whole, frac) = text.split_once('.').unwrap_or((text, ""));
    let digits = |t: &str| t.bytes().all(|b| b.is_ascii_digit());
    if whole.is_empty() || !digits(whole) || !digits(frac) || frac.len() > 2 {
        return None;
    }
    let cents = format!("{frac:0<2}").parse::<u64>().ok()?;
    whole
        .parse::<u64>()
        .ok()?
        .checked_mul(100)?
        .checked_add(cents)
}

/// Ask for the decision, and print the terms or the billing page. Nothing is accepted.
fn eligibility(
    socket: Option<PathBuf>,
    path: &std::path::Path,
    harness: &Harness,
    instrument: Option<&str>,
) -> R<()> {
    let mut st = live_session(socket.clone(), path)?;
    let (Some(origin), Some(agent), Some(token)) =
        (st.origin.clone(), st.agent_id.clone(), st.token.clone())
    else {
        return Err(Fail::new(format!(
            "{} holds no session. Run sf pair <pairing-url> first.",
            path.display()
        )));
    };
    let socket = socket_path(socket)?;
    let http = Http::new(&origin)?;
    let mut ccsd = CcsdClient::connect(&socket, CCSD_TIMEOUT).map_err(|e| ccsd_fail(&socket, e))?;
    let key = device_key(&mut ccsd, &socket, &mut st, path)?;
    let public_key = b64(&key.public_key);

    let c = http.call(
        "POST",
        "/v1/billing/eligibility/challenges",
        Some(&token),
        Some(&serde_json::json!({ "public_key": public_key })),
    )?;
    if c.status != 201 {
        return Err(billing_refusal("the device challenge", &c));
    }
    check_domain(text(&c.body, "/signature/domain"))?;
    let (Some(challenge_id), Some(message)) = (
        text(&c.body, "/challenge_id"),
        text(&c.body, "/message").and_then(|m| URL_SAFE_NO_PAD.decode(m).ok()),
    ) else {
        return Err(Fail::new(
            "the device challenge reply has no challenge_id or message. Update sf, or ask the Superfield operator.",
        ));
    };
    check_binding(
        &message,
        &device_context(&origin, &agent),
        &key.public_key,
        "Check that the state file names the right origin and agent.",
    )?;
    let signature = ccsd
        .sign(&key.key_id, &message)
        .map_err(|e| ccsd_fail(&socket, e))?;

    let mut request = serde_json::json!({
        "device": {
            "challenge_id": challenge_id,
            "public_key": public_key,
            "signature": b64(&signature),
        },
    });
    if let Some(h) = harness.json() {
        request["harness"] = h;
    }
    if let Some(token) = instrument {
        request["instrument"] = serde_json::json!({ "token": token });
    }
    let d = http.call(
        "POST",
        "/v1/billing/eligibility",
        Some(&token),
        Some(&request),
    )?;
    if d.status != 200 {
        return Err(billing_refusal("the eligibility decision", &d));
    }
    let signals = ["browser", "device", "harness", "payment_instrument"]
        .iter()
        .map(|k| {
            format!(
                "{k} {}",
                text(&d.body, &format!("/signals/{k}/status")).unwrap_or("unknown")
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let score = d
        .body
        .pointer("/score")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let threshold = d
        .body
        .pointer("/threshold")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let decision = text(&d.body, "/decision_id");
    let offer = d
        .body
        .get("offer")
        .filter(|_| d.body.get("eligible") == Some(&Value::Bool(true)));
    st.decision_id = None;
    st.terms_version = None;
    st.offer_minor = None;
    if let (Some(offer), Some(decision)) = (offer, decision) {
        let (Some(minor), Some(currency), Some(version)) = (
            offer.get("amount_minor").and_then(Value::as_u64),
            offer.get("currency").and_then(Value::as_str),
            offer.get("terms_version").and_then(Value::as_str),
        ) else {
            return Err(Fail::new(
                "the offer has no amount, currency, or terms version. Update sf, or ask the Superfield operator.",
            ));
        };
        st.decision_id = Some(decision.to_string());
        st.terms_version = Some(version.to_string());
        st.offer_minor = Some(minor);
        state::save(path, &st)?;
        println!("eligible: score {score} of {threshold} ({signals}).");
        println!(
            "Offer: an advance of up to {} {currency}, under {version}. Show your person these terms before they decide:",
            money(minor)
        );
        for term in offer
            .get("terms")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(t) = term.as_str() {
                println!("- {t}");
            }
        }
        println!(
            "Nothing is accepted yet. If your person agrees, run: sf accept-advance --amount {}",
            money(minor)
        );
        return Ok(());
    }
    state::save(path, &st)?;
    let url = text(&d.body, "/checkout/billing_url")
        .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
        .ok_or_else(|| {
            Fail::new("the decision names no billing page. Ask the Superfield operator.")
        })?;
    println!(
        "not eligible: score {score} of {threshold} ({signals}). You pay as you go from the first charge. Give your person this link and ask them to open it in the browser they paired with: {url}"
    );
    Ok(())
}

/// Take the advance the last `sf eligibility` offered. This is the explicit command.
fn accept_advance(socket: Option<PathBuf>, path: &std::path::Path, amount: Option<&str>) -> R<()> {
    let st = live_session(socket, path)?;
    let (Some(origin), Some(token), Some(decision), Some(version), Some(offered)) = (
        st.origin.clone(),
        st.token.clone(),
        st.decision_id.clone(),
        st.terms_version.clone(),
        st.offer_minor,
    ) else {
        return Err(Fail::new(
            "there is no offer to accept. Run sf eligibility first, and show your person the terms.",
        ));
    };
    let minor = match amount {
        None => offered,
        Some(text) => parse_amount(text)
            .filter(|m| (1..=offered).contains(m))
            .ok_or_else(|| {
                Fail::usage(format!(
                    "{text} is not an amount from 0.01 to {}. Use a number such as {}.",
                    money(offered),
                    money(offered)
                ))
            })?,
    };
    let r = Http::new(&origin)?.call(
        "POST",
        "/v1/billing/advance",
        Some(&token),
        Some(&serde_json::json!({
            "decision_id": decision,
            "accept": true,
            "amount_minor": minor,
            "terms_version": version,
        })),
    )?;
    match r.status {
        200 | 201 => {
            let currency = text(&r.body, "/advance/currency").unwrap_or("");
            let granted = r
                .body
                .pointer("/advance/granted_minor")
                .and_then(Value::as_u64)
                .unwrap_or(minor);
            let remaining = r
                .body
                .pointer("/advance/remaining_minor")
                .and_then(Value::as_u64)
                .unwrap_or(granted);
            println!(
                "advance {}: {} {currency} granted, {} {currency} remaining. Usage draws on it, and you pay the amount owed later.",
                text(&r.body, "/advance/status").unwrap_or("open"),
                money(granted),
                money(remaining)
            );
            Ok(())
        }
        403 => Err(Fail::new(
            "Platform will not extend an advance for the last decision. Run sf eligibility again, or pay as you go.",
        )),
        _ => Err(billing_refusal("the advance", &r)),
    }
}

/// A refusal on a credit route, with the rule that a stale session means `sf login`.
fn billing_refusal(step: &str, r: &Reply) -> Fail {
    match r.status {
        401 => Fail::new(format!(
            "{step}: Platform refused the stored session ({}). Run sf login to renew it.",
            r.error_code()
        )),
        _ => refusal(step, r),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDR: &str = "abcdefghijABCDEFGHIJ0123456789_-abcdefghijk";
    const ORIGIN: &str = "http://127.0.0.1:8080";
    const RK: &str = "recovery-public-key";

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
            format!(
                "superfield-claim\norigin={ORIGIN}\nprotocol=1\naddress={ADDR}\nrecovery_key={RK}"
            )
            .as_bytes(),
        ]
        .concat();
        assert!(check_binding(&ok, &claim_context(ORIGIN, ADDR, RK), &key, "").is_ok());
        assert!(check_binding(&ok, &claim_context("https://other", ADDR, RK), &key, "").is_err());
        assert!(check_binding(&ok, &claim_context(ORIGIN, ADDR, RK), &[5u8; 65], "").is_err());
        // A claim that names another recovery key is never signed.
        assert!(check_binding(&ok, &claim_context(ORIGIN, ADDR, "other-key"), &key, "").is_err());
    }

    #[test]
    fn the_recovery_challenge_of_a_claim_must_bind_address_agent_key_and_claim() {
        let rk = [6u8; 65];
        let claim = "6f1c2e7a-0000-4000-8000-000000000002";
        let msg = |ctx: &str| [b"tag".as_slice(), &rk, ctx.as_bytes()].concat();
        let ctx = claim_recovery_context(ORIGIN, ADDR, "agent-key", claim);
        assert!(ctx.starts_with("superfield-recovery-key-claim\norigin="));
        assert!(check_binding(&msg(&ctx), &ctx, &rk, "").is_ok());
        // Another address, agent key, claim, or origin is never signed, and neither is another key's challenge.
        for other in [
            claim_recovery_context(ORIGIN, &"B".repeat(43), "agent-key", claim),
            claim_recovery_context(ORIGIN, ADDR, "another-agent-key", claim),
            claim_recovery_context(
                ORIGIN,
                ADDR,
                "agent-key",
                "6f1c2e7a-0000-4000-8000-000000000003",
            ),
            claim_recovery_context("https://other", ADDR, "agent-key", claim),
            claim_context(ORIGIN, ADDR, RK),
        ] {
            assert!(
                check_binding(&msg(&other), &ctx, &rk, "").is_err(),
                "{other}"
            );
        }
        assert!(check_binding(&msg(&ctx), &ctx, &[7u8; 65], "").is_err());
    }

    #[test]
    fn a_session_challenge_must_bind_origin_and_protocol() {
        let key = [4u8; 65];
        let msg = |ctx: &str| [b"tag".as_slice(), &key, ctx.as_bytes()].concat();
        let ok = msg(&format!("superfield-session\norigin={ORIGIN}\nprotocol=1"));
        assert!(check_binding(&ok, &session_context(ORIGIN), &key, "").is_ok());
        assert!(check_binding(&ok, &session_context("https://other"), &key, "").is_err());
        assert!(check_binding(&ok, &session_context(ORIGIN), &[5u8; 65], "").is_err());
        // Another protocol version, or a claim challenge, is never signed as a session challenge.
        let v2 = msg(&format!("superfield-session\norigin={ORIGIN}\nprotocol=2"));
        assert!(check_binding(&v2, &session_context(ORIGIN), &key, "").is_err());
        let claim = msg(&claim_context(ORIGIN, ADDR, RK));
        assert!(check_binding(&claim, &session_context(ORIGIN), &key, "").is_err());
    }

    #[test]
    fn a_recovery_challenge_must_bind_the_new_address() {
        let key = [4u8; 65];
        let msg = |ctx: &str| [b"tag".as_slice(), &key, ctx.as_bytes()].concat();
        let ctx = recovery_context(ORIGIN, ADDR);
        assert!(ctx.starts_with("superfield-recovery\norigin="));
        assert!(check_binding(&msg(&ctx), &ctx, &key, "").is_ok());
        // Another address, another origin, or a claim or session challenge is never signed as recovery.
        let other = recovery_context(ORIGIN, &"B".repeat(43));
        assert!(check_binding(&msg(&other), &ctx, &key, "").is_err());
        let elsewhere = recovery_context("https://other", ADDR);
        assert!(check_binding(&msg(&elsewhere), &ctx, &key, "").is_err());
        assert!(check_binding(&msg(&claim_context(ORIGIN, ADDR, RK)), &ctx, &key, "").is_err());
        assert!(check_binding(&msg(&session_context(ORIGIN)), &ctx, &key, "").is_err());
    }

    #[test]
    fn a_restore_signs_only_restore_challenges() {
        let key = [4u8; 65];
        let tenant = "6f1c2e7a-0000-4000-8000-000000000002";
        let msg = |ctx: &str| [b"tag".as_slice(), &key, ctx.as_bytes()].concat();
        let ctx = join_agent_context(Join::Restore, ORIGIN, tenant, ADDR);
        assert!(ctx.starts_with("superfield-organization-restore\norigin="));
        assert!(check_binding(&msg(&ctx), &ctx, &key, "").is_ok());
        // An enrollment challenge, or one for another tenant, is never signed as a restoration.
        let enroll = join_agent_context(Join::Enroll, ORIGIN, tenant, ADDR);
        assert!(check_binding(&msg(&enroll), &ctx, &key, "").is_err());
        let other = join_agent_context(Join::Restore, ORIGIN, "someone-else", ADDR);
        assert!(check_binding(&msg(&other), &ctx, &key, "").is_err());
        // The owner's approval names the action and the new key.
        let approval = approval_context(Join::Restore, ORIGIN, tenant, "NEW");
        assert!(approval.starts_with("superfield-recovery-key-restore\norigin="));
        let enroll_approval = approval_context(Join::Enroll, ORIGIN, tenant, "NEW");
        assert!(check_binding(&msg(&enroll_approval), &approval, &key, "").is_err());
    }

    #[test]
    fn the_pairing_document_names_the_recovery_paths() {
        let mut d = doc();
        d["recovery"]["available"] = true.into();
        let p = check_pairing_document(&d, ORIGIN, ADDR, "recovery").unwrap();
        assert_eq!(p.challenge, "/v1/recoveries/challenges");
        assert_eq!(p.submit, "/v1/recoveries");
        d["recovery"]["available"] = false.into();
        assert!(check_pairing_document(&d, ORIGIN, ADDR, "recovery").is_err());
        let mut d = doc();
        d["recovery"]["available"] = true.into();
        d["recovery"]["submit_path"] = "//evil.example/r".into();
        assert!(check_pairing_document(&d, ORIGIN, ADDR, "recovery").is_err());
    }

    #[test]
    fn the_origin_document_names_the_session_paths() {
        let mut d: Value =
            serde_json::from_str(include_str!("../../../contracts/agent-discovery.v1.json"))
                .unwrap();
        // The origin document says claims are unavailable; renewal does not care.
        let p = check_origin_document(&d).unwrap();
        assert_eq!(p.challenge, "/v1/sessions/challenges");
        assert_eq!(p.submit, "/v1/sessions");
        d["session"]["submit_path"] = "https://evil.example/sessions".into();
        assert!(check_origin_document(&d).is_err());
        let mut d: Value =
            serde_json::from_str(include_str!("../../../contracts/agent-discovery.v1.json"))
                .unwrap();
        d["signature"]["domain"] = b64(b"another-domain\0").into();
        assert!(check_origin_document(&d)
            .unwrap_err()
            .message
            .contains("refuses to sign"));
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
            (404, "unknown_agent", "Pair again"),
            (410, "pairing_address_revoked", "revoked by a recovery"),
            (429, "", "Wait a minute"),
        ] {
            let m = refusal("x", &r(status, code)).message;
            assert!(m.contains(want), "{status} {code}: {m}");
        }
    }

    #[test]
    fn a_device_challenge_must_bind_origin_protocol_and_agent() {
        let key = [4u8; 65];
        let agent = "6f1c2e7a-0000-4000-8000-000000000001";
        let msg = |ctx: &str| [b"tag".as_slice(), &key, ctx.as_bytes()].concat();
        let ctx = device_context(ORIGIN, agent);
        assert!(ctx.starts_with("superfield-device\norigin="));
        assert!(check_binding(&msg(&ctx), &ctx, &key, "").is_ok());
        assert!(check_binding(
            &msg(&device_context("https://other", agent)),
            &ctx,
            &key,
            ""
        )
        .is_err());
        assert!(check_binding(&msg(&device_context(ORIGIN, "someone")), &ctx, &key, "").is_err());
        // A session challenge is never signed as a device challenge.
        assert!(check_binding(&msg(&session_context(ORIGIN)), &ctx, &key, "").is_err());
    }

    #[test]
    fn amounts_parse_to_minor_units() {
        assert_eq!(parse_amount("10"), Some(1000));
        assert_eq!(parse_amount("10.5"), Some(1050));
        assert_eq!(parse_amount("0.01"), Some(1));
        for bad in ["", ".5", "1.234", "-1", "1,5", "ten"] {
            assert_eq!(parse_amount(bad), None, "{bad}");
        }
        assert_eq!(money(1000), "10.00");
        assert_eq!(money(5), "0.05");
    }
}
