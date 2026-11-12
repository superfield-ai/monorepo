//! The live recording driver (TEST-C-003): send one named request to a real endpoint and write what comes back as a
//! golden fixture through [`crate::fixtures::record`], so the header allowlist, the scrubber, and the URL rules apply
//! exactly as they do to a response the caller already holds.
//!
//! An operator runs it by hand with `melt fixtures record`. Nothing runs it on its own: no test, no CI job, and no
//! scheduled task calls it, and it needs network access to the endpoint. melt-test's own tests drive it against a
//! loopback server only.
//!
//! The credential comes from one place: a file the operator names. It is never read from an environment variable or
//! from the command line, and a request header given on the command line may not carry one. The credential is sent
//! as a sensitive header value, and three checks keep it out of everything the driver produces:
//!
//! - the fixture: after `record`, the fixture text is scanned for the credential in plaintext, hex, and base64 forms
//!   ([`crate::password::scan`]); a hit refuses the fixture, and nothing is written;
//! - an error: every error message is scanned the same way, and one that holds the credential is replaced by a
//!   fixed message;
//! - the output: the driver reports only the fixture name, the status, and the path.

use std::path::{Path, PathBuf};
use std::time::Duration;

use melt_http::header::{HeaderName, HeaderValue};
use melt_http::{empty, full, Client, Method};
use serde_json::json;

use crate::fixtures::{record, valid_name, Recorded, MAX_BODY};
use crate::password;

/// The longest credential file read, in bytes.
pub const MAX_CREDENTIAL: u64 = 16 * 1024;
/// The shortest credential accepted. A shorter one could match ordinary text, so the leak scan would mean nothing.
pub const MIN_CREDENTIAL: usize = 8;

/// Where the credential goes in the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placement {
    /// `Authorization: Bearer <credential>`.
    Bearer,
    /// `<name>: <credential>`, such as `x-api-key`.
    Header(String),
}

/// One named request to record.
#[derive(Debug, Clone)]
pub struct LiveRequest {
    /// The fixture name, and so the file name `<name>.json`.
    pub name: String,
    pub method: Method,
    pub url: String,
    /// Extra request headers, such as `content-type` or an API version. None may carry a credential.
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    /// The file that holds the credential, and nothing else but an optional trailing newline.
    pub credential_file: PathBuf,
    pub placement: Placement,
    /// Certificate authorities in PEM for an `https` endpoint. melt-http trusts nothing else.
    pub trust_pem: Option<Vec<u8>>,
    /// The fixtures directory.
    pub dir: PathBuf,
    pub timeout: Duration,
}

/// What a successful recording reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recording {
    pub path: PathBuf,
    pub status: u16,
}

/// True when the scrubber treats `name` as a sensitive key, or it is a header that carries credentials.
fn credential_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "authorization" | "proxy-authorization" | "cookie"
    ) || anomaly::scrub::scrub_value(&json!({ lower.clone(): "x" })).get(&lower)
        != Some(&json!("x"))
}

fn header_name(name: &str) -> Result<HeaderName, String> {
    HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| "a request header name is not valid".to_string())
}

/// Check everything that can be checked before the credential is read.
fn check_request(req: &LiveRequest) -> Result<(), String> {
    if !valid_name(&req.name) {
        return Err("a fixture name is lowercase letters, digits, dashes, and underscores, starting with a letter".into());
    }
    let Some((scheme, rest)) = req.url.split_once("://") else {
        return Err("the URL needs an http or https scheme".into());
    };
    if scheme != "http" && scheme != "https" {
        return Err("the URL needs an http or https scheme".into());
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return Err(
            "the URL holds user credentials; put the credential in the credential file".into(),
        );
    }
    if scheme == "https" && req.trust_pem.is_none() {
        return Err("an https URL needs --trust with the certificate authorities in PEM".into());
    }
    if let Placement::Header(name) = &req.placement {
        header_name(name)?;
    }
    for (name, value) in &req.headers {
        header_name(name)?;
        if credential_header(name) {
            return Err(format!(
                "the request header {name} carries a credential; the credential comes only from the credential file"
            ));
        }
        HeaderValue::from_str(value)
            .map_err(|_| format!("the request header {name} has a value that is not valid"))?;
    }
    Ok(())
}

/// Read the credential from `path`: one line, at least [`MIN_CREDENTIAL`] characters, with no control characters.
/// A missing or unreadable file is refused by its path. No message holds the file's content.
pub fn read_credential(path: &Path) -> Result<String, String> {
    let shown = path.display();
    let meta = std::fs::metadata(path)
        .map_err(|_| format!("the credential file {shown} cannot be read"))?;
    if !meta.is_file() {
        return Err(format!("the credential file {shown} is not a file"));
    }
    if meta.len() > MAX_CREDENTIAL {
        return Err(format!(
            "the credential file {shown} is over {MAX_CREDENTIAL} bytes"
        ));
    }
    let bytes =
        std::fs::read(path).map_err(|_| format!("the credential file {shown} cannot be read"))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| format!("the credential file {shown} is not UTF-8 text"))?;
    let credential = text.strip_suffix('\n').unwrap_or(&text);
    let credential = credential.strip_suffix('\r').unwrap_or(credential);
    if credential.chars().any(char::is_control) {
        return Err(format!(
            "the credential file {shown} holds more than one line"
        ));
    }
    if credential.trim() != credential {
        return Err(format!(
            "the credential file {shown} has spaces around the credential"
        ));
    }
    if credential.chars().count() < MIN_CREDENTIAL {
        return Err(format!(
            "the credential in {shown} is shorter than {MIN_CREDENTIAL} characters"
        ));
    }
    Ok(credential.to_string())
}

/// An error message the credential never reaches: one that holds any form of it is replaced whole.
fn shielded(message: String, credential: &str) -> String {
    if password::scan(&message, credential).is_empty() {
        message
    } else {
        "the error text held the credential, so it is withheld".into()
    }
}

/// Send `req` and write its fixture. Returns where it was written and the status.
pub async fn record_live(req: &LiveRequest, now: u64) -> Result<Recording, String> {
    check_request(req)?;
    let credential = read_credential(&req.credential_file)?;
    send_and_write(req, &credential, now)
        .await
        .map_err(|e| shielded(e, &credential))
}

async fn send_and_write(
    req: &LiveRequest,
    credential: &str,
    now: u64,
) -> Result<Recording, String> {
    let mut builder = Client::builder().timeout(req.timeout);
    if let Some(pem) = &req.trust_pem {
        builder = builder.trust_pem(pem).map_err(|e| e.to_string())?;
    }
    let client = builder.build();
    let body = match &req.body {
        Some(b) => full(b.clone()),
        None => empty(),
    };
    let mut http_req =
        melt_http::request(req.method.clone(), &req.url, body).map_err(|e| e.to_string())?;
    let headers = http_req.headers_mut();
    for (name, value) in &req.headers {
        let value = HeaderValue::from_str(value)
            .map_err(|_| format!("the request header {name} is not valid"))?;
        headers.append(header_name(name)?, value);
    }
    let (name, text) = match &req.placement {
        Placement::Bearer => (
            melt_http::header::AUTHORIZATION,
            format!("Bearer {credential}"),
        ),
        Placement::Header(name) => (header_name(name)?, credential.to_string()),
    };
    let mut value = HeaderValue::from_str(&text)
        .map_err(|_| "the credential cannot be sent as a header value".to_string())?;
    value.set_sensitive(true);
    headers.insert(name, value);

    let response = client
        .send(http_req, None)
        .await
        .map_err(|e| e.to_string())?;
    let status = response.status().as_u16();
    let response_headers: Vec<(String, String)> = response
        .response
        .headers()
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|v| (k.as_str().to_string(), v.to_string()))
        })
        .collect();
    let bytes = response.bytes(MAX_BODY).await.map_err(|e| e.to_string())?;
    let live = Recorded {
        status,
        headers: response_headers,
        body: bytes.to_vec(),
    };
    let fixture = record(&req.name, &req.url, &live, now)?;
    let text = serde_json::to_string(&fixture.to_json()).map_err(|e| e.to_string())?;
    if !password::scan(&text, credential).is_empty() {
        return Err(format!(
            "the response to {} repeats the credential where the fixture would keep it, so no fixture was written",
            req.name
        ));
    }
    let path = fixture.write(&req.dir)?;
    Ok(Recording { path, status })
}

const USAGE: &str = "usage: melt fixtures record <name> --url URL --credential-file PATH [--credential-header NAME] \
[--method METHOD] [--header NAME:VALUE]... [--body-file PATH] [--trust PEM] [--dir DIR] [--timeout SECONDS]";

/// Parse `melt fixtures record` arguments (after `record`). No message echoes an argument's value, since an
/// operator who mistypes a flag might have put a secret beside it.
pub fn parse_args(args: &[String]) -> Result<LiveRequest, String> {
    let mut name = None;
    let mut url = None;
    let mut credential_file = None;
    let mut placement = Placement::Bearer;
    let mut method = Method::GET;
    let mut headers = Vec::new();
    let mut body = None;
    let mut trust_pem = None;
    let mut dir = PathBuf::from("tests/fixtures");
    let mut timeout = Duration::from_secs(60);
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = |flag: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value\n{USAGE}"))
        };
        match arg.as_str() {
            "--url" => url = Some(value("--url")?),
            "--credential-file" => {
                credential_file = Some(PathBuf::from(value("--credential-file")?))
            }
            "--credential-header" => {
                let h = value("--credential-header")?.to_ascii_lowercase();
                placement = if h == "authorization" {
                    Placement::Bearer
                } else {
                    Placement::Header(h)
                };
            }
            "--method" => {
                let m = value("--method")?.to_ascii_uppercase();
                method = Method::from_bytes(m.as_bytes())
                    .map_err(|_| "--method is not an HTTP method".to_string())?;
            }
            "--header" => {
                let h = value("--header")?;
                let (k, v) = h
                    .split_once(':')
                    .ok_or_else(|| "--header is NAME:VALUE".to_string())?;
                let k = k.trim().to_ascii_lowercase();
                if credential_header(&k) {
                    return Err(format!(
                        "the request header {k} carries a credential; the credential comes only from the credential file"
                    ));
                }
                headers.push((k, v.trim().to_string()));
            }
            "--body-file" => {
                let p = value("--body-file")?;
                body = Some(
                    std::fs::read(&p).map_err(|_| format!("the body file {p} cannot be read"))?,
                );
            }
            "--trust" => {
                let p = value("--trust")?;
                trust_pem = Some(
                    std::fs::read(&p).map_err(|_| format!("the trust file {p} cannot be read"))?,
                );
            }
            "--dir" => dir = PathBuf::from(value("--dir")?),
            "--timeout" => {
                let secs: u64 = value("--timeout")?
                    .parse()
                    .ok()
                    .filter(|s| (1..=600).contains(s))
                    .ok_or_else(|| "--timeout is whole seconds from 1 to 600".to_string())?;
                timeout = Duration::from_secs(secs);
            }
            s if s.starts_with('-') => {
                return Err(format!("an argument is not a known flag\n{USAGE}"))
            }
            _ if name.is_none() => name = Some(arg.clone()),
            _ => {
                return Err(format!(
                    "only one fixture name is recorded at a time\n{USAGE}"
                ))
            }
        }
    }
    Ok(LiveRequest {
        name: name.ok_or_else(|| format!("the fixture name is missing\n{USAGE}"))?,
        method,
        url: url.ok_or_else(|| format!("--url is missing\n{USAGE}"))?,
        headers,
        body,
        credential_file: credential_file
            .ok_or_else(|| format!("--credential-file is missing\n{USAGE}"))?,
        placement,
        trust_pem,
        dir,
        timeout,
    })
}

/// `melt fixtures record`: parse, send on a runtime of its own, and return the line to print. Must not be called
/// from inside a tokio runtime.
pub fn cli(args: &[String], now: u64) -> Result<String, String> {
    let req = parse_args(args)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start the runtime: {e}"))?;
    let done = runtime.block_on(record_live(&req, now))?;
    Ok(format!(
        "fixtures: recorded {} (status {}) to {}\n",
        req.name,
        done.status,
        done.path.display()
    ))
}
