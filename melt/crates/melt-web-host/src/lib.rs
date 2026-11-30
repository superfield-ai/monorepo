//! A host that serves only a verified signed web bundle and forwards `/api` (`melt/docs/design/web-host.md`).
//!
//! [`Host::start`] verifies the bundle before it binds the socket, and serves the verified bytes from memory. It
//! holds no private key and reads no environment variable.

mod forward;

use std::collections::BTreeMap;
use std::fmt;
use std::io::Read as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use melt_http::header::{self, HeaderValue};
use melt_http::{Bytes, HeaderMap, Method, Request, Response, Router, Server, StatusCode};
use melt_web_bundle::{content_type, is_hashed, verify, TrustedKey, Verified, MANIFEST_FILE};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// Everything under here, and `/api` itself, goes to the upstream.
const API_PREFIX: &str = "/api/";
const INDEX: &str = "index.html";
const CSP_FILE: &str = "csp.json";
const NO_CACHE: &str = "no-cache";
const IMMUTABLE: &str = "public, max-age=31536000, immutable";
const NO_TRANSFORM: &str = "no-transform";
/// Largest manifest read to name a hidden file, the limit `verify` reads up to.
const MAX_MANIFEST_READ: u64 = 1 << 20;

/// What the host is started with. No field is secret: a trusted key file holds a public key.
#[derive(Debug, Clone)]
pub struct Config {
    pub listen: SocketAddr,
    /// The bundle to serve.
    pub bundle: PathBuf,
    /// PEM P-256 public key files. A bundle must be signed by one of them.
    pub trusted_keys: Vec<PathBuf>,
    /// The environment the bundle must be signed for.
    pub environment: String,
    /// The name the bundle must be signed for.
    pub name: String,
    /// Where `/api` goes: `http://host:port`.
    pub api_upstream: String,
    /// The previous release, whose hashed assets stay servable.
    pub previous: Option<PathBuf>,
    /// Add `no-transform` to the `Cache-Control` of every answer, the upstream's included.
    pub no_transform: bool,
}

/// Why the host did not start. `Display` is the refusal's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// `melt_web_bundle` refused a bundle or a trusted key file.
    Bundle(melt_web_bundle::Refusal),
    /// This trusted key path is inside a bundle, so trust would come from the bundle.
    TrustedKeyInBundle(PathBuf),
    /// A bundle lists this path, which has a segment that starts with a dot.
    HiddenFile(String),
    /// A bundle lists this file, which has no known content type.
    ContentType(String),
    /// The previous bundle's version is not below the current one.
    PreviousVersion,
    /// The current bundle lists no `index.html`.
    Index,
    /// `csp.json` is missing or is not a list of SHA-256 script hashes.
    Csp,
    /// The API upstream is not `http://host:port`.
    ApiUpstream(String),
    /// The listen address could not be bound.
    Listen(SocketAddr, String),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::Bundle(r) => r.fmt(f),
            Refusal::TrustedKeyInBundle(p) => {
                write!(f, "trusted key {} is inside a bundle", p.display())
            }
            // Escaped, so a path never adds a line to the log.
            Refusal::HiddenFile(p) => write!(f, "hidden file {}", p.escape_default()),
            // A manifest path needs no escape.
            Refusal::ContentType(p) => write!(f, "content type {p}"),
            Refusal::PreviousVersion => f.write_str("previous version"),
            Refusal::Index => f.write_str(INDEX),
            Refusal::Csp => f.write_str(CSP_FILE),
            Refusal::ApiUpstream(u) => write!(f, "api upstream {u}"),
            Refusal::Listen(a, e) => write!(f, "listen {a}: {e}"),
        }
    }
}

impl std::error::Error for Refusal {}

impl From<melt_web_bundle::Refusal> for Refusal {
    fn from(r: melt_web_bundle::Refusal) -> Refusal {
        Refusal::Bundle(r)
    }
}

/// The release a host serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub environment: String,
    pub name: String,
    pub version: u64,
    pub build_id: String,
    /// The fingerprint of the trusted key that signed it.
    pub fingerprint: String,
}

/// A host that is serving. Dropping it starts the shutdown.
pub struct RunningHost {
    address: SocketAddr,
    release: Release,
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl RunningHost {
    /// The bound address.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    pub fn release(&self) -> &Release {
        &self.release
    }

    /// Stop accepting, let the requests in flight finish, and return.
    pub async fn shutdown(self) {
        let _ = self.stop.send(());
        let _ = self.task.await;
    }
}

/// Which deliberate fault a defeat run injects. Only debug builds have it.
#[cfg(debug_assertions)]
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Defeat {
    /// The server is built without `forward_prefix`.
    NoForwardPrefix,
    /// The start accepts a file with no known content type, and serves it as `application/octet-stream`.
    SkipTypeCheck,
}

/// The web host.
pub struct Host;

impl Host {
    /// Verifies everything, then binds `config.listen` and serves. A refusal comes before the bind, so nothing is
    /// ever served from an unverified bundle.
    pub async fn start(config: Config) -> Result<RunningHost, Refusal> {
        Host::start_with(config, true, None).await
    }

    /// [`Host::start`] with a fault injected for a defeat run.
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub async fn start_defeated(config: Config, defeat: Defeat) -> Result<RunningHost, Refusal> {
        let untyped = (defeat == Defeat::SkipTypeCheck).then_some("application/octet-stream");
        Host::start_with(config, defeat != Defeat::NoForwardPrefix, untyped).await
    }

    /// `untyped` is the type of a file that has none. Only a defeat run gives one. Without it such a file is refused.
    async fn start_with(
        config: Config,
        forward_prefix: bool,
        untyped: Option<&'static str>,
    ) -> Result<RunningHost, Refusal> {
        let upstream = forward::Upstream::new(&config.api_upstream)
            .ok_or_else(|| Refusal::ApiUpstream(config.api_upstream.clone()))?;
        let (site, release) = Site::load(&config, untyped)?;

        let refused = |e: std::io::Error| Refusal::Listen(config.listen, e.to_string());
        let listener = TcpListener::bind(config.listen).await.map_err(refused)?;
        let address = listener.local_addr().map_err(refused)?;

        let no_transform = config.no_transform;
        let mut own_headers = site.guards.clone();
        if no_transform {
            add_no_transform(&mut own_headers);
        }
        let (site, upstream) = (Arc::new(site), Arc::new(upstream));
        // One layer answers every request, so every method gets an answer with the host's headers, and no router
        // answer goes out without them.
        // melt-http answers the probes and the 404 for a refused path before the layer, and gets the same headers.
        let mut server = Server::new(Router::new())
            .own_answer_headers(own_headers)
            .layer(Arc::new(move |req: Request, _next| {
                let (site, upstream) = (site.clone(), upstream.clone());
                Box::pin(async move {
                    let path = req.path();
                    let mut res = if path == "/api" || path.starts_with(API_PREFIX) {
                        upstream.forward(req, &site.guards).await
                    } else {
                        site.respond(req.method(), req.path())
                    };
                    // Added last, so it joins whatever cache directives the file or the upstream gave.
                    if no_transform {
                        add_no_transform(res.headers_mut());
                    }
                    res
                })
            }));
        if forward_prefix {
            server = server.forward_prefix(API_PREFIX);
        }
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            // `serve` returns only after the shutdown: a failed accept is retried.
            let _ = server
                .serve(listener, async {
                    let _ = stopped.await;
                })
                .await;
        });
        Ok(RunningHost {
            address,
            release,
            stop,
            task,
        })
    }
}

/// One verified file and its content type.
struct File {
    bytes: Bytes,
    content_type: &'static str,
}

/// The verified bytes the host serves.
struct Site {
    current: BTreeMap<String, File>,
    previous: BTreeMap<String, File>,
    /// `X-Content-Type-Options` and the policy: on every answer the host makes, never on the upstream's.
    guards: HeaderMap,
}

impl Site {
    fn load(config: &Config, untyped: Option<&'static str>) -> Result<(Site, Release), Refusal> {
        let bundles = || std::iter::once(&config.bundle).chain(&config.previous);
        let mut keys = Vec::new();
        for path in &config.trusted_keys {
            if bundles().any(|dir| is_inside(path, dir)) {
                return Err(Refusal::TrustedKeyInBundle(path.clone()));
            }
            keys.push(TrustedKey::read(path)?);
        }

        let bundle = verified(&config.bundle, &keys, config)?;
        let current = typed(bundle.files, untyped)?;
        let version = bundle.manifest.version;
        let previous = match &config.previous {
            Some(dir) => {
                let previous = verified(dir, &keys, config)?;
                let files = typed(previous.files, untyped)?;
                if previous.manifest.version >= version {
                    return Err(Refusal::PreviousVersion);
                }
                files
            }
            None => BTreeMap::new(),
        };

        let release = Release {
            environment: bundle.manifest.environment,
            name: bundle.manifest.name,
            version,
            build_id: bundle.manifest.build_id,
            fingerprint: bundle.fingerprint,
        };
        if !current.contains_key(INDEX) {
            return Err(Refusal::Index);
        }
        let csp = current
            .get(CSP_FILE)
            .and_then(|file| policy(&file.bytes))
            .ok_or(Refusal::Csp)?;
        let site = Site {
            current,
            previous,
            guards: guards(csp),
        };
        Ok((site, release))
    }

    /// The answer to a request outside `/api`. A name is matched byte for byte, with no percent decoding: a bundle
    /// name holds no byte that needs it.
    fn respond(&self, method: &Method, path: &str) -> Response {
        let mut res = if method != Method::GET && method != Method::HEAD {
            let mut res = melt_http::refusal(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
            res.headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
            res
        } else {
            let name = match path {
                "/" => INDEX,
                _ => path.strip_prefix('/').unwrap_or(path),
            };
            match self.file(name) {
                Some((file, immutable)) => file_response(file, immutable),
                None => melt_http::refusal(StatusCode::NOT_FOUND, "not found"),
            }
        };
        res.headers_mut().extend(self.guards.clone());
        res
    }

    /// The file `name`, and whether the name carries a content hash. The previous release answers only for a
    /// hashed name the current one lacks, and never for `index.html`.
    fn file(&self, name: &str) -> Option<(&File, bool)> {
        let immutable = name != INDEX && is_hashed(name);
        let file = self
            .current
            .get(name)
            .or_else(|| self.previous.get(name).filter(|_| immutable))?;
        Some((file, immutable))
    }
}

/// The headers every answer the host makes carries.
fn guards(csp: HeaderValue) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_SECURITY_POLICY, csp);
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers
}

/// Adds `no-transform` to `Cache-Control`, which tells a relay or an edge not to rewrite the body. Headers that
/// already name it, in any case, stay as they are. Otherwise they become one header that keeps every directive.
fn add_no_transform(headers: &mut HeaderMap) {
    let values = headers.get_all(header::CACHE_CONTROL);
    let mut directives = values
        .iter()
        .flat_map(|value| value.as_bytes().split(|&byte| byte == b','));
    if directives.any(|d| d.trim_ascii().eq_ignore_ascii_case(NO_TRANSFORM.as_bytes())) {
        return;
    }
    let mut list: Vec<u8> = Vec::new();
    for value in values.iter().filter(|value| !value.is_empty()) {
        list.extend_from_slice(value.as_bytes());
        list.extend_from_slice(b", ");
    }
    list.extend_from_slice(NO_TRANSFORM.as_bytes());
    // Every part was a header value or the directive, so the join is one too.
    if let Ok(value) = HeaderValue::from_bytes(&list) {
        headers.insert(header::CACHE_CONTROL, value);
    }
}

fn file_response(file: &File, immutable: bool) -> Response {
    let mut res = http::Response::new(melt_http::full(file.bytes.clone()));
    let headers = res.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(file.content_type),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(if immutable { IMMUTABLE } else { NO_CACHE }),
    );
    res
}

/// Gives each file of a verified bundle its content type, and refuses the first file that has none.
fn typed(
    files: BTreeMap<String, Vec<u8>>,
    untyped: Option<&'static str>,
) -> Result<BTreeMap<String, File>, Refusal> {
    files
        .into_iter()
        .map(|(name, bytes)| match content_type(&name).or(untyped) {
            Some(content_type) => {
                let bytes = Bytes::from(bytes);
                Ok((
                    name,
                    File {
                        bytes,
                        content_type,
                    },
                ))
            }
            None => Err(Refusal::ContentType(name)),
        })
        .collect()
}

/// Verifies one bundle, with nothing served, and refuses one that lists a hidden file.
fn verified(dir: &Path, keys: &[TrustedKey], config: &Config) -> Result<Verified, Refusal> {
    match verify(dir, keys, &config.environment, &config.name, 0) {
        Ok(bundle) => match bundle.files.keys().find(|path| is_hidden(path)) {
            Some(path) => Err(Refusal::HiddenFile(path.clone())),
            None => Ok(bundle),
        },
        // `manifest` comes after the signature check, so the manifest is signed by a trusted key. A path with a `/`
        // is outside the manifest rules, and a hidden one is still refused by its own name.
        Err(melt_web_bundle::Refusal::Manifest) => Err(match listed_hidden_file(dir) {
            Some(path) => Refusal::HiddenFile(path),
            None => melt_web_bundle::Refusal::Manifest.into(),
        }),
        Err(refusal) => Err(refusal.into()),
    }
}

/// The first hidden path a manifest that did not parse lists.
fn listed_hidden_file(dir: &Path) -> Option<String> {
    let mut bytes = Vec::new();
    std::fs::File::open(dir.join(MANIFEST_FILE))
        .ok()?
        .take(MAX_MANIFEST_READ)
        .read_to_end(&mut bytes)
        .ok()?;
    let manifest: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    manifest["files"]
        .as_array()?
        .iter()
        .filter_map(|file| file["path"].as_str())
        .find(|path| is_hidden(path))
        .map(str::to_string)
}

/// Whether a segment of `path` starts with a dot. Paths under `.well-known/` are public by their purpose.
fn is_hidden(path: &str) -> bool {
    !path.starts_with(".well-known/") && path.split('/').any(|segment| segment.starts_with('.'))
}

/// Whether the key path `key` is inside `dir`: the file it resolves to, or the directory entry that names it.
fn is_inside(key: &Path, dir: &Path) -> bool {
    let Ok(dir) = dir.canonicalize() else {
        return false;
    };
    let parent = match key.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let entry = parent
        .canonicalize()
        .ok()
        .zip(key.file_name())
        .map(|(parent, name)| parent.join(name));
    [key.canonicalize().ok(), entry]
        .into_iter()
        .flatten()
        .any(|path| path.starts_with(&dir))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CspFile {
    #[serde(rename = "script-src")]
    script_src: Vec<String>,
}

/// The Content-Security-Policy for the hashes of `csp.json`, or `None` when the file is malformed.
fn policy(csp_file: &[u8]) -> Option<HeaderValue> {
    // serde would also read the struct from a JSON array.
    if csp_file.trim_ascii_start().first() != Some(&b'{') {
        return None;
    }
    let file: CspFile = serde_json::from_slice(csp_file).ok()?;
    let mut scripts = String::from("'self'");
    for source in &file.script_src {
        if !is_sha256_source(source) {
            return None;
        }
        scripts.push(' ');
        scripts.push_str(source);
    }
    HeaderValue::from_str(&format!(
        "default-src 'self'; script-src {scripts}; style-src 'self'; connect-src 'self'; img-src 'self'; \
         object-src 'none'; base-uri 'none'; frame-ancestors 'self'"
    ))
    .ok()
}

/// `'sha256-<44 base64 characters>'`, the base64 of 32 bytes.
fn is_sha256_source(source: &str) -> bool {
    source
        .strip_prefix("'sha256-")
        .and_then(|rest| rest.strip_suffix('\''))
        .is_some_and(|hash| {
            hash.len() == 44 && STANDARD.decode(hash).is_ok_and(|bytes| bytes.len() == 32)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `Cache-Control` headers an answer that had `before` ends with.
    fn merged(before: &[&'static str]) -> Vec<String> {
        let mut headers = HeaderMap::new();
        for value in before {
            headers.append(header::CACHE_CONTROL, HeaderValue::from_static(value));
        }
        add_no_transform(&mut headers);
        headers
            .get_all(header::CACHE_CONTROL)
            .iter()
            .map(|value| value.to_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn an_absent_cache_control_becomes_no_transform() {
        assert_eq!(merged(&[]), ["no-transform"]);
        assert_eq!(merged(&[""]), ["no-transform"]);
    }

    #[test]
    fn a_value_without_the_directive_gets_it_at_the_end() {
        assert_eq!(merged(&["no-cache"]), ["no-cache, no-transform"]);
        // A longer name that only holds the directive's letters is another directive.
        assert_eq!(
            merged(&["x-no-transform"]),
            ["x-no-transform, no-transform"]
        );
    }

    #[test]
    fn a_value_with_the_directive_in_any_case_is_unchanged() {
        for value in [
            "no-transform",
            "No-Transform",
            "no-store, NO-TRANSFORM",
            "no-transform,private",
            "private ,\tno-transform , max-age=0",
        ] {
            assert_eq!(merged(&[value]), [value]);
        }
    }

    #[test]
    fn every_directive_of_every_value_is_kept() {
        assert_eq!(
            merged(&["private, max-age=0"]),
            ["private, max-age=0, no-transform"]
        );
        assert_eq!(
            merged(&["private", "", "max-age=0, must-revalidate"]),
            ["private, max-age=0, must-revalidate, no-transform"]
        );
        // The second header already says it, so neither header changes.
        assert_eq!(
            merged(&["private", "No-Transform"]),
            ["private", "No-Transform"]
        );
    }
}
