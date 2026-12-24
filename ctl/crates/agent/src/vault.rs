//! `kind: vault` (`workctl-credential-manager`): fetch one field of one KV v2
//! secret from a HashiCorp Vault compatible server.
//!
//! Deliberately small: one HTTP/1.1 request per call with `Connection: close`,
//! over plain TCP for `http://` (development servers) or a blocking rustls
//! stream for `https://`, trusting the webpki roots plus an optional
//! `ca_file`. Authentication is a token — literal or from a named variable —
//! or an AppRole login that trades `role_id`/`secret_id` for a token first.
//! Nothing here caches, renews or stores a token: the token lives for one
//! fetch and the fetched bytes live for one run (see `credentials.rs`).

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

/// How long one request may take, connect included.
const TIMEOUT: Duration = Duration::from_secs(20);

/// Where a vendor login sits in Vault and how to authenticate to read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultSource {
    /// `http://host:port` or `https://host:port`.
    pub address: String,
    /// KV v2 mount, e.g. `secret`.
    pub mount: String,
    /// Secret path under the mount, e.g. `agents/claude`.
    pub path: String,
    /// The key inside the secret's data holding the login file's contents.
    pub field: String,
    pub auth: VaultAuth,
    /// Extra PEM roots for a private CA, added to the webpki roots.
    pub ca_file: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultAuth {
    /// A token: literal (discouraged, it sits in the config file) or the name
    /// of a variable in workctl's own environment that carries it.
    Token {
        token: Option<String>,
        token_env: Option<String>,
    },
    /// AppRole: `POST /v1/auth/<mount>/login` with role and secret ids; the
    /// secret id may likewise come from a named variable.
    AppRole {
        mount: String,
        role_id: String,
        secret_id: Option<String>,
        secret_id_env: Option<String>,
    },
}

impl VaultSource {
    /// `vault <address> <mount>/<path>#<field>` — how messages name this source.
    pub fn describe(&self) -> String {
        format!(
            "vault {} {}/{}#{}",
            self.address, self.mount, self.path, self.field
        )
    }
}

#[derive(Deserialize)]
struct LoginReply {
    auth: Option<LoginAuth>,
    #[serde(default)]
    errors: Vec<String>,
}

#[derive(Deserialize)]
struct LoginAuth {
    client_token: String,
}

#[derive(Deserialize)]
struct KvReply {
    data: Option<KvOuter>,
    #[serde(default)]
    errors: Vec<String>,
}

#[derive(Deserialize)]
struct KvOuter {
    data: Option<serde_json::Map<String, serde_json::Value>>,
}

/// Fetch the configured field as bytes. Every error names the source.
pub fn fetch(
    source: &VaultSource,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<u8>, String> {
    let name = source.describe();
    let token = resolve_token(source, env).map_err(|e| format!("{name}: {e}"))?;
    let url = format!(
        "{}/v1/{}/data/{}",
        source.address.trim_end_matches('/'),
        source.mount.trim_matches('/'),
        source.path.trim_matches('/')
    );
    let (status, body) = request(source, "GET", &url, &[("X-Vault-Token", &token)], None)
        .map_err(|e| format!("{name}: {e}"))?;
    let reply: KvReply = serde_json::from_str(&body)
        .map_err(|e| format!("{name}: HTTP {status} with a body that is not Vault JSON: {e}"))?;
    if status != 200 {
        return Err(format!(
            "{name}: Vault refused the read (HTTP {status}): {}",
            if reply.errors.is_empty() {
                "no error text".to_string()
            } else {
                reply.errors.join("; ")
            }
        ));
    }
    let data = reply.data.and_then(|d| d.data).ok_or_else(|| {
        format!(
            "{name}: the reply carries no data.data object (is {} a KV v2 mount?)",
            source.mount
        )
    })?;
    let value = data.get(&source.field).ok_or_else(|| {
        let known: Vec<&String> = data.keys().collect();
        format!(
            "{name}: the secret has no field {:?} (fields: {:?})",
            source.field, known
        )
    })?;
    Ok(match value {
        serde_json::Value::String(s) => s.clone().into_bytes(),
        other => other.to_string().into_bytes(),
    })
}

fn resolve_token(
    source: &VaultSource,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<String, String> {
    match &source.auth {
        VaultAuth::Token { token, token_env } => {
            if let Some(t) = token.as_deref().filter(|t| !t.is_empty()) {
                return Ok(t.to_string());
            }
            let var = token_env.as_deref().unwrap_or("VAULT_TOKEN");
            env(var)
                .filter(|t| !t.is_empty())
                .ok_or_else(|| format!("no token: auth.token is unset and ${var} is empty"))
        }
        VaultAuth::AppRole {
            mount,
            role_id,
            secret_id,
            secret_id_env,
        } => {
            let secret = match secret_id.as_deref().filter(|s| !s.is_empty()) {
                Some(s) => s.to_string(),
                None => {
                    let var = secret_id_env.as_deref().unwrap_or("VAULT_SECRET_ID");
                    env(var).filter(|s| !s.is_empty()).ok_or_else(|| {
                        format!("no AppRole secret id: auth.secret_id is unset and ${var} is empty")
                    })?
                }
            };
            let url = format!(
                "{}/v1/auth/{}/login",
                source.address.trim_end_matches('/'),
                mount.trim_matches('/')
            );
            let body = serde_json::json!({ "role_id": role_id, "secret_id": secret }).to_string();
            let (status, text) = request(source, "POST", &url, &[], Some(&body))?;
            let reply: LoginReply = serde_json::from_str(&text).map_err(|e| {
                format!(
                    "AppRole login returned HTTP {status} with a body that is not Vault JSON: {e}"
                )
            })?;
            if status != 200 {
                return Err(format!(
                    "AppRole login refused (HTTP {status}): {}",
                    if reply.errors.is_empty() {
                        "no error text".to_string()
                    } else {
                        reply.errors.join("; ")
                    }
                ));
            }
            reply
                .auth
                .map(|a| a.client_token)
                .filter(|t| !t.is_empty())
                .ok_or_else(|| "AppRole login succeeded without a client_token".to_string())
        }
    }
}

#[derive(Debug)]
struct Url {
    tls: bool,
    host: String,
    port: u16,
    path: String,
}

fn parse_url(url: &str) -> Result<Url, String> {
    let (tls, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!(
            "address {url:?} must start with http:// or https://"
        ));
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !h.contains(']') || h.ends_with(']') => {
            let port = p
                .parse::<u16>()
                .map_err(|_| format!("address {url:?} has a bad port {p:?}"))?;
            (h.trim_matches(['[', ']']).to_string(), port)
        }
        _ => (
            authority.trim_matches(['[', ']']).to_string(),
            if tls { 443 } else { 80 },
        ),
    };
    if host.is_empty() {
        return Err(format!("address {url:?} has no host"));
    }
    Ok(Url {
        tls,
        host,
        port,
        path: path.to_string(),
    })
}

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

fn connect(source: &VaultSource, url: &Url) -> Result<Box<dyn Stream>, String> {
    let addrs = format!("{}:{}", url.host, url.port);
    let tcp = std::net::ToSocketAddrs::to_socket_addrs(&addrs)
        .map_err(|e| format!("cannot resolve {addrs}: {e}"))?
        .next()
        .ok_or_else(|| format!("cannot resolve {addrs}: no addresses"))
        .and_then(|addr| {
            TcpStream::connect_timeout(&addr, TIMEOUT)
                .map_err(|e| format!("cannot connect to {addrs}: {e}"))
        })?;
    tcp.set_read_timeout(Some(TIMEOUT)).ok();
    tcp.set_write_timeout(Some(TIMEOUT)).ok();
    if !url.tls {
        return Ok(Box::new(tcp));
    }
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(ca) = &source.ca_file {
        let file = std::fs::File::open(ca)
            .map_err(|e| format!("cannot read ca_file {}: {e}", ca.display()))?;
        let mut reader = std::io::BufReader::new(file);
        for cert in rustls_pemfile::certs(&mut reader) {
            let cert = cert.map_err(|e| format!("ca_file {} is not PEM: {e}", ca.display()))?;
            roots.add(cert).map_err(|e| {
                format!(
                    "ca_file {} holds an unusable certificate: {e}",
                    ca.display()
                )
            })?;
        }
    }
    // The provider is named here because rustls cannot choose one when a build
    // links both ring and aws-lc-rs. A library installs no process-level one.
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS setup failed: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let server_name = rustls_pki_types::ServerName::try_from(url.host.clone())
        .map_err(|e| format!("{} is not a valid TLS server name: {e}", url.host))?;
    let conn = rustls::ClientConnection::new(Arc::new(config), server_name)
        .map_err(|e| format!("TLS setup failed: {e}"))?;
    Ok(Box::new(rustls::StreamOwned::new(conn, tcp)))
}

/// One request, one response, connection closed. Returns status and body.
fn request(
    source: &VaultSource,
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> Result<(u16, String), String> {
    let parsed = parse_url(url)?;
    let mut stream = connect(source, &parsed)?;
    let mut req = format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAccept: application/json\r\nUser-Agent: workctl\r\n",
        parsed.path, parsed.host
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(b) = body {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            b.len()
        ));
    }
    req.push_str("\r\n");
    if let Some(b) = body {
        req.push_str(b);
    }
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("cannot send the request: {e}"))?;
    let mut raw = Vec::new();
    if let Err(e) = stream.read_to_end(&mut raw) {
        // A server that closes without a clean TLS shutdown still delivered
        // the response; only an empty read is a failure.
        if raw.is_empty() {
            return Err(format!("cannot read the response: {e}"));
        }
    }
    parse_response(&raw)
}

fn parse_response(raw: &[u8]) -> Result<(u16, String), String> {
    let split =
        find(raw, b"\r\n\r\n").ok_or_else(|| "the response has no header block".to_string())?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or_default();
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("bad status line {status_line:?}"))?;
    let chunked = lines.any(|l| {
        l.to_ascii_lowercase().starts_with("transfer-encoding:")
            && l.to_ascii_lowercase().contains("chunked")
    });
    let body = &raw[split + 4..];
    let body = if chunked {
        dechunk(body)?
    } else {
        body.to_vec()
    };
    Ok((status, String::from_utf8_lossy(&body).into_owned()))
}

fn dechunk(mut body: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let eol = find(body, b"\r\n").ok_or_else(|| "truncated chunked body".to_string())?;
        let size_text = String::from_utf8_lossy(&body[..eol]);
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| format!("bad chunk size {size_text:?}"))?;
        body = &body[eol + 2..];
        if size == 0 {
            return Ok(out);
        }
        if body.len() < size {
            return Err("truncated chunk".to_string());
        }
        out.extend_from_slice(&body[..size]);
        body = &body[size..];
        body = body.strip_prefix(b"\r\n").unwrap_or(body);
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
pub(crate) mod test_double {
    //! A loopback HTTP/1.1 server speaking just enough of Vault's API for the
    //! tests: AppRole login and a KV v2 read, with configurable refusals.
    //! `start_tls` serves the same API over TLS. It names its crypto provider
    //! and installs none, so it cannot hide a client that names none.

    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    #[derive(Default, Clone)]
    pub struct Behaviour {
        /// Token the KV read accepts.
        pub token: String,
        /// AppRole (role_id, secret_id) that logs in to `token`.
        pub approle: Option<(String, String)>,
        /// `<mount>/<path>` → JSON object of fields.
        pub secrets: Vec<(String, serde_json::Value)>,
        /// Answer chunked instead of Content-Length.
        pub chunked: bool,
    }

    pub struct Server {
        pub address: String,
        pub requests: Arc<Mutex<Vec<String>>>,
    }

    pub fn start(behaviour: Behaviour) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let b = behaviour.clone();
                let seen = Arc::clone(&seen);
                std::thread::spawn(move || {
                    serve(&mut stream, &b, &seen);
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                });
            }
        });
        Server { address, requests }
    }

    /// A certificate authority made for one test.
    pub struct TestCa {
        pub pem: String,
        issuer: rcgen::Issuer<'static, rcgen::KeyPair>,
    }

    pub fn test_ca() -> TestCa {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::default();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let pem = params.self_signed(&key).unwrap().pem();
        TestCa {
            pem,
            issuer: rcgen::Issuer::new(params, key),
        }
    }

    /// `start` over TLS, with a certificate for 127.0.0.1 signed by `ca`.
    pub fn start_tls(behaviour: Behaviour, ca: &TestCa) -> Server {
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["127.0.0.1".to_string()])
            .unwrap()
            .signed_by(&key, &ca.issuer)
            .unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![cert.der().clone()],
                    rustls_pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
                )
                .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("https://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        std::thread::spawn(move || {
            for tcp in listener.incoming().flatten() {
                let b = behaviour.clone();
                let seen = Arc::clone(&seen);
                let conn = rustls::ServerConnection::new(Arc::clone(&config)).unwrap();
                std::thread::spawn(move || {
                    let mut stream = rustls::StreamOwned::new(conn, tcp);
                    serve(&mut stream, &b, &seen);
                    stream.conn.send_close_notify();
                    let _ = stream.flush();
                    let _ = stream.sock.shutdown(std::net::Shutdown::Both);
                });
            }
        });
        Server { address, requests }
    }

    fn serve(stream: &mut (impl Read + Write), b: &Behaviour, seen: &Mutex<Vec<String>>) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let (head_end, mut body_len) = loop {
            let n = stream.read(&mut chunk).unwrap_or(0);
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(i) = super::find(&buf, b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..i]).to_string();
                let len = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                    })
                    .unwrap_or(0);
                break (i + 4, len);
            }
        };
        while buf.len() < head_end + body_len {
            let n = stream.read(&mut chunk).unwrap_or(0);
            if n == 0 {
                body_len = buf.len() - head_end;
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
        let body = String::from_utf8_lossy(&buf[head_end..head_end + body_len]).to_string();
        let mut first = head.lines().next().unwrap_or_default().split_whitespace();
        let method = first.next().unwrap_or_default().to_string();
        let path = first.next().unwrap_or_default().to_string();
        seen.lock().unwrap().push(format!("{method} {path}"));
        let token = head.lines().find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("x-vault-token:")
                .map(|_| l.split_once(':').unwrap().1.trim().to_string())
        });

        let (status, json) = if method == "POST"
            && path.starts_with("/v1/auth/")
            && path.ends_with("/login")
        {
            let req: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
            match &b.approle {
                Some((role, secret))
                    if req["role_id"] == serde_json::json!(role)
                        && req["secret_id"] == serde_json::json!(secret) =>
                {
                    (200, serde_json::json!({"auth": {"client_token": b.token}}))
                }
                _ => (
                    400,
                    serde_json::json!({"errors": ["invalid role or secret ID"]}),
                ),
            }
        } else if method == "GET" && path.starts_with("/v1/") {
            if token.as_deref() != Some(b.token.as_str()) {
                (403, serde_json::json!({"errors": ["permission denied"]}))
            } else {
                let rel = path.trim_start_matches("/v1/");
                let found = b.secrets.iter().find(|(k, _)| {
                    let (mount, p) = k.split_once('/').unwrap_or((k, ""));
                    rel == format!("{mount}/data/{p}")
                });
                match found {
                    Some((_, fields)) => (
                        200,
                        serde_json::json!({"data": {"data": fields, "metadata": {"version": 1}}}),
                    ),
                    None => (404, serde_json::json!({"errors": []})),
                }
            }
        } else {
            (404, serde_json::json!({"errors": ["unsupported path"]}))
        };
        let text = json.to_string();
        let response = if b.chunked {
            let mut r = format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
            for part in text.as_bytes().chunks(7) {
                r.push_str(&format!("{:x}\r\n", part.len()));
                r.push_str(std::str::from_utf8(part).unwrap());
                r.push_str("\r\n");
            }
            r.push_str("0\r\n\r\n");
            r
        } else {
            format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                text.len()
            )
        };
        let _ = stream.write_all(response.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::test_double::{start, start_tls, test_ca, Behaviour, TestCa};
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn source(address: &str, auth: VaultAuth) -> VaultSource {
        VaultSource {
            address: address.to_string(),
            mount: "secret".into(),
            path: "agents/claude".into(),
            field: "credentials".into(),
            auth,
            ca_file: None,
        }
    }

    fn behaviour() -> Behaviour {
        Behaviour {
            token: "s.good".into(),
            approle: Some(("role-1".into(), "secret-1".into())),
            secrets: vec![(
                "secret/agents/claude".into(),
                serde_json::json!({"credentials": "{\"claudeAiOauth\":{\"expiresAt\":99999999999999}}", "other": 1}),
            )],
            chunked: false,
        }
    }

    #[test]
    fn a_literal_token_reads_the_field() {
        let server = start(behaviour());
        let src = source(
            &server.address,
            VaultAuth::Token {
                token: Some("s.good".into()),
                token_env: None,
            },
        );
        let bytes = fetch(&src, &no_env).unwrap();
        assert!(String::from_utf8(bytes).unwrap().contains("claudeAiOauth"));
        let seen = server.requests.lock().unwrap().clone();
        assert_eq!(seen, vec!["GET /v1/secret/data/agents/claude"]);
    }

    #[test]
    fn a_token_from_the_environment_and_a_chunked_reply_both_work() {
        let mut b = behaviour();
        b.chunked = true;
        let server = start(b);
        let src = source(
            &server.address,
            VaultAuth::Token {
                token: None,
                token_env: Some("MY_VAULT".into()),
            },
        );
        let env = |name: &str| (name == "MY_VAULT").then(|| "s.good".to_string());
        assert!(String::from_utf8(fetch(&src, &env).unwrap())
            .unwrap()
            .contains("claudeAiOauth"));
        let err = fetch(&src, &no_env).unwrap_err();
        assert!(err.contains("$MY_VAULT is empty"), "{err}");
        assert!(err.contains("vault http://"), "{err}");
    }

    #[test]
    fn approle_logs_in_first_and_a_wrong_secret_is_refused_by_name() {
        let server = start(behaviour());
        let good = source(
            &server.address,
            VaultAuth::AppRole {
                mount: "approle".into(),
                role_id: "role-1".into(),
                secret_id: Some("secret-1".into()),
                secret_id_env: None,
            },
        );
        assert!(fetch(&good, &no_env).is_ok());
        assert_eq!(
            server.requests.lock().unwrap().clone(),
            vec![
                "POST /v1/auth/approle/login",
                "GET /v1/secret/data/agents/claude"
            ]
        );
        let bad = source(
            &server.address,
            VaultAuth::AppRole {
                mount: "approle".into(),
                role_id: "role-1".into(),
                secret_id: Some("nope".into()),
                secret_id_env: None,
            },
        );
        let err = fetch(&bad, &no_env).unwrap_err();
        assert!(err.contains("AppRole login refused (HTTP 400)"), "{err}");
        assert!(err.contains("invalid role or secret ID"), "{err}");
        assert!(err.starts_with(&bad.describe()), "{err}");
    }

    #[test]
    fn a_refused_read_a_missing_field_and_an_unreachable_server_all_name_the_source() {
        let server = start(behaviour());
        let denied = source(
            &server.address,
            VaultAuth::Token {
                token: Some("s.wrong".into()),
                token_env: None,
            },
        );
        let err = fetch(&denied, &no_env).unwrap_err();
        assert!(
            err.contains("refused the read (HTTP 403)") && err.contains("permission denied"),
            "{err}"
        );
        assert!(err.starts_with(&denied.describe()), "{err}");

        let mut missing = source(
            &server.address,
            VaultAuth::Token {
                token: Some("s.good".into()),
                token_env: None,
            },
        );
        missing.field = "nope".into();
        let err = fetch(&missing, &no_env).unwrap_err();
        assert!(
            err.contains("no field \"nope\"") && err.contains("credentials"),
            "{err}"
        );

        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let gone = source(
            &addr,
            VaultAuth::Token {
                token: Some("s.good".into()),
                token_env: None,
            },
        );
        let err = fetch(&gone, &no_env).unwrap_err();
        assert!(err.contains("cannot connect"), "{err}");
        assert!(err.starts_with(&gone.describe()), "{err}");
    }

    /// Writes the CA to a file of this test's own and returns its path.
    fn ca_file(tag: &str, ca: &TestCa) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "forge-agent-vault-{tag}-{}.pem",
            std::process::id()
        ));
        std::fs::write(&path, &ca.pem).unwrap();
        path
    }

    fn https_source(address: &str, ca_file: Option<PathBuf>) -> VaultSource {
        let auth = VaultAuth::Token {
            token: Some("s.good".into()),
            token_env: None,
        };
        VaultSource {
            ca_file,
            ..source(address, auth)
        }
    }

    /// Installs no crypto provider, on purpose: `connect` must name its own.
    /// A sibling test cannot hide that, because the fetch must leave the
    /// process with no provider either.
    #[test]
    fn an_https_vault_signed_by_the_ca_file_reads_the_field() {
        let ca = test_ca();
        let server = start_tls(behaviour(), &ca);
        assert!(server.address.starts_with("https://"));
        let pem = ca_file("trusted", &ca);
        let fetched = fetch(&https_source(&server.address, Some(pem.clone())), &no_env);
        let _ = std::fs::remove_file(&pem);
        assert_eq!(
            String::from_utf8(fetched.unwrap()).unwrap(),
            "{\"claudeAiOauth\":{\"expiresAt\":99999999999999}}"
        );
        assert_eq!(
            server.requests.lock().unwrap().clone(),
            vec!["GET /v1/secret/data/agents/claude"]
        );
        assert!(
            rustls::crypto::CryptoProvider::get_default().is_none(),
            "the fetch installed a process-level crypto provider"
        );
    }

    #[test]
    fn an_https_vault_with_an_untrusted_certificate_is_refused_by_name() {
        let server = start_tls(behaviour(), &test_ca());
        let other = ca_file("other", &test_ca());
        for ca in [Some(other.clone()), None] {
            let src = https_source(&server.address, ca);
            let err = fetch(&src, &no_env).unwrap_err();
            assert!(err.starts_with(&src.describe()), "{err}");
            assert!(err.contains("invalid peer certificate"), "{err}");
        }
        let _ = std::fs::remove_file(&other);
        // The token was never sent to the server it could not verify.
        assert!(server.requests.lock().unwrap().is_empty());
    }

    #[test]
    fn urls_are_parsed_with_defaults_and_refused_without_a_scheme() {
        let u = parse_url("https://vault.example.com/v1/x").unwrap();
        assert!(u.tls && u.port == 443 && u.host == "vault.example.com" && u.path == "/v1/x");
        let u = parse_url("http://127.0.0.1:8200").unwrap();
        assert!(!u.tls && u.port == 8200 && u.path == "/");
        assert!(parse_url("vault.example.com:8200")
            .unwrap_err()
            .contains("http://"));
    }
}
