//! The HTTP API source adapter (blueprint ETL-A-001, ETL-P-001, ETL-P-004, ETL-D-005, ETL-D-006, ETL-X-006).
//!
//! The protocol is `melt_http::Client`, the pooled hyper client melt already has (`docs/decisions.md`, 2026-11-04,
//! melt-etl reads HTTP APIs through melt-http). melt writes only the layer that maps the ETL `Source` trait onto a
//! paged JSON API:
//!
//! - The list endpoint answers `GET <list_url>?after=<position>&limit=<n>` (plus `after_tie=<tie>` when the API
//!   orders ties by a numeric field) with a JSON array of elements in ascending order. The cursor is the element's
//!   integer sort position. ETL-X-006 refuses page numbers. A provider token is an item-level cursor ETL-X-006
//!   allows, but it cannot be compared, so it must meet ETL-P-002 through the journal's own commit sequence: that is
//!   `graph::GraphDeltaSource` and `Runner::run_tokens`, not this adapter (`docs/decisions.md`, 2026-11-13).
//! - Identity is the collection's epoch as the API reports it: a response header, a field of an identity endpoint,
//!   or a fixed label when the API has no reset notion. It is read at the start of a run and checked again on every
//!   list response, the HTTP twin of the IMAP adapter's UIDVALIDITY check (ETL-P-004). A change mid-run is
//!   `SourceError::Contract` and nothing of the changed page is returned.
//! - The item id is `<identity>:<api id>`, each part escaped like a stream key, so the sink's unique key absorbs a
//!   re-read (ETL-D-005) and an id that repeats under a new identity is a new item.
//! - The adapter holds no cursor. `fetch_after` is a pure function of its `after` argument and the API's state. It
//!   sends only `GET`, never an acknowledge or delete, so the API is never advanced ahead of the journal (ETL-P-001).
//! - Transport errors, timeouts, HTTP 429 and 5xx are retried inside one call, with backoff doubling from
//!   `backoff_base` up to `backoff_cap`, honouring `Retry-After` capped by the same cap, at most `max_attempts`
//!   tries. When the bound is spent the call is `SourceError::Unavailable`. Any other status, a body over
//!   `max_response_bytes`, or a body that is not a JSON array fails at once, with no retry.
//! - The bearer token comes from a `melt_http::TokenProvider` (`HttpApiConfig::token_provider`), such as
//!   `melt_http::oauth::ClientCredentials`, which fetches and refreshes an OAuth 2.0 client-credentials token. A fixed
//!   `HttpApiConfig::bearer` is wrapped in `melt_http::StaticToken`, so it keeps working as before. Each try asks the
//!   provider for the token. On a 401 under a provider that refreshes, the adapter calls `invalidate()` and retries
//!   that request once with a fresh token. A second 401, or a 401 under a fixed token, fails at once.
//! - One item's body is fetched by URL with `fetch_item` (`ItemFetcher::fetch_item`, `HttpApiSource::fetch_item`, or
//!   the one-off `fetch_item(cfg, url, cap)`). It runs through the same attempt loop as the list path, with the same
//!   TLS trust, token provider, 401 retry, retry bound, backoff and `Retry-After` (ETL-P-004). Any 4xx but 429 is `ItemBody::Failed` at
//!   once. A body over the caller's cap is `ItemBody::OverCap` and is never read whole into memory (ETL-D-005).
//!   `fetch_item` follows no redirect. `ItemFetcher::fetch_content` follows one hop, to an absolute `Location` that
//!   keeps the first URL's scheme and passes the same trust rule, with no `Authorization` header on the hop. No error
//!   carries that `Location`, only its digest. `melt_http::Client` itself follows no redirect.
//! - An element that cannot be used (not an object, no usable id or position, over `max_item_bytes`) is
//!   `Fetched::Bad`, so the runner's `Config.poison` decides whether to quarantine it or halt (ETL-D-006). A whole
//!   page that cannot be used is never a poison item.
//!
//! Overlap (`Config.overlap`) counts positions, because `Cursor::back` subtracts positions and zeroes the tie. It
//! suits an API whose position is dense or a stable integer order. An API whose position is sparse, such as a
//! timestamp, must use a small overlap. `HttpApiConfig::max_overlap` bounds it, and a Melt app calls
//! `HttpApiSource::check_runner_config` before `Runner::run`.
//!
//! An element with no usable position has no place in the order of its own. It is placed just after the element
//! before it: the previous element's position, with the tie raised by one for each such element in a row. It is
//! never given a position of its own invention. Without a tie field the API ignores ties, so a later page that
//! starts at such a cursor returns those elements again, and the ones at or before `after` are skipped there.
//!
//! The source is blocking, like `melt-pg` and the IMAP adapter. Each `HttpApiSource` owns a single-threaded tokio
//! runtime and blocks on it, so it must be called from a blocking thread, never from inside an async task.

use crate::config::{escape_component, Config};
use crate::source::{token_digest, Cursor, Fetched, Item, Source, SourceError};
use melt_core::Redacted;
use melt_http::header::HeaderValue;
pub use melt_http::{backoff, parse_retry_after, retry_delay};
use melt_http::{check_url, Bytes, Client, ClientError, Method, StaticToken, TokenProvider};
use serde_json::value::RawValue;
use serde_json::Value;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// The hard ceiling on `HttpApiConfig::max_overlap`, in positions.
pub const MAX_OVERLAP_CEILING: i64 = 10_000;
/// The largest page the adapter asks for, the runner's own batch ceiling.
pub const MAX_PAGE_SIZE: usize = 5_000;

/// Where the collection's identity (the epoch) comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentitySource {
    /// The API has no reset notion. The label is the epoch for ever, so a reset of the API cannot be detected.
    Fixed(String),
    /// A response header the API sets on every list response. `identity()` reads it from a one-item list probe.
    Header(String),
    /// `GET url` answers a JSON object whose `field` holds the identity, as a string or an integer. It is read at
    /// the start of a run and again after every list response.
    Endpoint { url: String, field: String },
}

pub struct HttpApiConfig {
    /// A label for the stream, used in the stream key. Not a URL and not a credential.
    pub name: String,
    /// The list endpoint. `after`, `limit` and, with a tie field, `after_tie` are appended as query parameters.
    pub list_url: String,
    /// A fixed bearer token, sent as a `melt_http::StaticToken`. Leave it `None` when `token_provider` is set.
    pub bearer: Option<Redacted<String>>,
    /// Where each request's bearer token comes from, such as `melt_http::oauth::ClientCredentials`. On a 401 the
    /// adapter calls `invalidate()` and retries that request once.
    pub token_provider: Option<Arc<dyn TokenProvider>>,
    /// The certificate authorities trusted for `https`, as PEM. There are no operating system roots; the one
    /// exception is the opt-in `trust_public_roots`, which this excludes.
    pub trust_pem: Option<Vec<u8>>,
    /// Trust the Mozilla root set compiled into melt-http for `https` to a public API
    /// (`melt_http::ClientBuilder::trust_public_roots`). Off by default. Exclusive with `trust_pem`.
    pub trust_public_roots: bool,
    pub identity: IdentitySource,
    /// The element field that holds the API's stable id (a string or an integer).
    pub id_field: String,
    /// The element field that holds the non-negative integer sort position.
    pub position_field: String,
    /// The element field that holds a non-negative integer tie-breaker, when the API orders ties by one.
    pub tie_field: Option<String>,
    /// The most elements asked for in one request.
    pub page_size: usize,
    /// The deadline for one request, body included.
    pub timeout: Duration,
    /// Tries per request, the first included.
    pub max_attempts: u32,
    pub backoff_base: Duration,
    /// The longest wait between two tries, for the doubling backoff and for `Retry-After` alike.
    pub backoff_cap: Duration,
    pub max_response_bytes: usize,
    /// Largest element accepted. A bigger one is a bad item, and its raw bytes are kept only up to this size.
    pub max_item_bytes: usize,
    /// The largest `Config.overlap` this source accepts, in positions. At most `MAX_OVERLAP_CEILING`.
    pub max_overlap: i64,
}

impl HttpApiConfig {
    /// Defaults for everything but the stream name, the list URL and the identity.
    pub fn new(name: &str, list_url: &str, identity: IdentitySource) -> HttpApiConfig {
        HttpApiConfig {
            name: name.into(),
            list_url: list_url.into(),
            bearer: None,
            token_provider: None,
            trust_pem: None,
            trust_public_roots: false,
            identity,
            id_field: "id".into(),
            position_field: "position".into(),
            tie_field: None,
            page_size: 100,
            timeout: Duration::from_secs(30),
            max_attempts: 5,
            backoff_base: Duration::from_millis(200),
            backoff_cap: Duration::from_secs(30),
            max_response_bytes: 16 * 1024 * 1024,
            max_item_bytes: 1024 * 1024,
            max_overlap: 0,
        }
    }

    /// Refuses a config the adapter cannot run safely.
    pub fn check(&self) -> Result<(), String> {
        if self.name.is_empty() {
            return Err("name must not be empty".into());
        }
        if self.bearer.is_some() && self.token_provider.is_some() {
            return Err("set bearer or token_provider, not both".into());
        }
        if self.trust_pem.is_some() && self.trust_public_roots {
            return Err(
                "trust_pem and trust_public_roots are exclusive: trust the caller's PEM or the public roots, never both"
                    .into(),
            );
        }
        let trusted = self.trust_pem.is_some() || self.trust_public_roots;
        check_url("list_url", &self.list_url, trusted)?;
        if self.list_url.contains('#') {
            return Err("list_url must not have a fragment".into());
        }
        match &self.identity {
            IdentitySource::Fixed(label) if label.is_empty() => {
                return Err("the fixed identity label must not be empty".into())
            }
            IdentitySource::Header(h) if h.is_empty() => {
                return Err("the identity header name must not be empty".into())
            }
            IdentitySource::Endpoint { url, field } => {
                check_url("the identity endpoint", url, trusted)?;
                if field.is_empty() {
                    return Err("the identity field must not be empty".into());
                }
            }
            _ => {}
        }
        if self.id_field.is_empty()
            || self.position_field.is_empty()
            || self.tie_field.as_deref() == Some("")
        {
            return Err("the id, position and tie field names must not be empty".into());
        }
        if self.page_size == 0 || self.page_size > MAX_PAGE_SIZE {
            return Err(format!("page_size must be 1 to {MAX_PAGE_SIZE}"));
        }
        if self.timeout.is_zero() {
            return Err("timeout must be more than zero".into());
        }
        if self.max_attempts == 0 {
            return Err("max_attempts must be at least 1".into());
        }
        if self.backoff_cap < self.backoff_base {
            return Err("backoff_cap must not be less than backoff_base".into());
        }
        if self.max_response_bytes == 0 || self.max_item_bytes == 0 {
            return Err("max_response_bytes and max_item_bytes must be more than zero".into());
        }
        if !(0..=MAX_OVERLAP_CEILING).contains(&self.max_overlap) {
            return Err(format!("max_overlap must be 0 to {MAX_OVERLAP_CEILING}"));
        }
        Ok(())
    }
}

impl fmt::Debug for HttpApiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpApiConfig")
            .field("name", &self.name)
            .field("list_url", &self.list_url)
            .field("bearer", &self.bearer)
            .field("token_provider", &self.token_provider)
            .field("trusted", &self.trust_pem.is_some())
            .field("trust_public_roots", &self.trust_public_roots)
            .field("identity", &self.identity)
            .field("page_size", &self.page_size)
            .field("max_attempts", &self.max_attempts)
            .field("max_overlap", &self.max_overlap)
            .finish_non_exhaustive()
    }
}

/// `<identity>:<api id>`, each part escaped so neither can forge the separator.
pub fn item_id(identity: &str, api_id: &str) -> String {
    format!(
        "{}:{}",
        escape_component(identity),
        escape_component(api_id)
    )
}

/// The id of an element that has no usable id of its own, built from where it sits.
pub fn synthetic_id(identity: &str, position: Option<i64>, cursor: Cursor) -> String {
    match position {
        Some(p) => format!("{}:pos{p}", escape_component(identity)),
        None => format!(
            "{}:pos{}.{}",
            escape_component(identity),
            cursor.position,
            cursor.tie
        ),
    }
}

/// An identity value as the API reported it. Absent, empty or not UTF-8 is never an epoch.
pub fn identity_value(what: &str, value: Option<&[u8]>) -> Result<String, SourceError> {
    let Some(bytes) = value else {
        return Err(SourceError::Unavailable(format!("{what} is absent")));
    };
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Err(SourceError::Unavailable(format!("{what} is not UTF-8")));
    };
    if text.trim().is_empty() {
        return Err(SourceError::Unavailable(format!("{what} is empty")));
    }
    Ok(text.to_string())
}

fn identity_from_json(body: &[u8], field: &str) -> Result<String, SourceError> {
    let what = format!("identity field {field:?}");
    let doc: Value = serde_json::from_slice(body).map_err(|e| {
        SourceError::Unavailable(format!(
            "the identity response is not JSON (line {}, column {})",
            e.line(),
            e.column()
        ))
    })?;
    let text = match doc.get(field) {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => Some(n.to_string()),
        _ => None,
    };
    identity_value(&what, text.as_deref().map(str::as_bytes))
}

/// The bound on `Config.overlap`.
pub fn check_overlap(max_overlap: i64, overlap: i64) -> Result<(), String> {
    if overlap > max_overlap {
        return Err(format!(
            "Config.overlap {overlap} is more than this source's max_overlap {max_overlap}"
        ));
    }
    Ok(())
}

/// What one element is, before it gets its cursor.
struct Parsed {
    api_id: Option<String>,
    position: Result<i64, String>,
    tie: Result<i64, String>,
    problem: Option<String>,
}

fn int_field(obj: &serde_json::Map<String, Value>, field: &str) -> Result<Option<i64>, String> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => match n.as_i64() {
            Some(v) if v >= 0 => Ok(Some(v)),
            _ => Err(format!("field {field:?} is not a non-negative integer")),
        },
        Some(_) => Err(format!("field {field:?} is not a non-negative integer")),
    }
}

fn parse_element(raw: &[u8], cfg: &Classify) -> Parsed {
    let obj = match serde_json::from_slice::<Value>(raw) {
        Ok(Value::Object(o)) => o,
        _ => {
            return Parsed {
                api_id: None,
                position: Err("the element is not a JSON object".into()),
                tie: Ok(0),
                problem: Some("the element is not a JSON object".into()),
            }
        }
    };
    let api_id = match obj.get(&cfg.id_field) {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => Some(n.to_string()),
        _ => None,
    };
    let position = match int_field(&obj, &cfg.position_field) {
        Ok(Some(p)) => Ok(p),
        Ok(None) => Err(format!("field {:?} is missing", cfg.position_field)),
        Err(e) => Err(e),
    };
    let tie = match &cfg.tie_field {
        None => Ok(0),
        Some(t) => int_field(&obj, t).map(|v| v.unwrap_or(0)),
    };
    let mut problems = Vec::new();
    if api_id.is_none() {
        problems.push(format!(
            "field {:?} is missing or not a usable id",
            cfg.id_field
        ));
    }
    if let Err(e) = &position {
        problems.push(e.clone());
    }
    if let Err(e) = &tie {
        problems.push(e.clone());
    }
    if raw.len() > cfg.max_item_bytes {
        problems.push(format!(
            "the element is {} bytes, over max_item_bytes {}",
            raw.len(),
            cfg.max_item_bytes
        ));
    }
    Parsed {
        api_id,
        position,
        tie,
        problem: if problems.is_empty() {
            None
        } else {
            Some(problems.join("; "))
        },
    }
}

/// The parts of the config that classify a page.
pub struct Classify {
    pub id_field: String,
    pub position_field: String,
    pub tie_field: Option<String>,
    pub max_item_bytes: usize,
}

impl Classify {
    fn of(cfg: &HttpApiConfig) -> Classify {
        Classify {
            id_field: cfg.id_field.clone(),
            position_field: cfg.position_field.clone(),
            tie_field: cfg.tie_field.clone(),
            max_item_bytes: cfg.max_item_bytes,
        }
    }
}

/// Turn one page of raw elements into fetched items, strictly after `after` and in order, or a contract error.
/// `limit` is what was asked for, so a full page that held nothing new is told apart from the end of the stream.
pub fn classify_page(
    identity: &str,
    elements: &[&[u8]],
    after: Cursor,
    limit: usize,
    cfg: &Classify,
) -> Result<Vec<Fetched>, SourceError> {
    // Without a tie field the API knows nothing of ties, so placed elements count from the position's own tie 0.
    let mut anchor = if cfg.tie_field.is_none() {
        Cursor::new(after.position, 0)
    } else {
        after
    };
    let mut placed = 0i64;
    let mut prev = after;
    let mut out = Vec::with_capacity(elements.len());
    for raw in elements {
        let p = parse_element(raw, cfg);
        let position = p.position.as_ref().ok().copied();
        let cursor = match (position, &p.tie) {
            (Some(pos), Ok(tie)) => {
                anchor = Cursor::new(pos, *tie);
                placed = 0;
                anchor
            }
            (Some(pos), Err(_)) => {
                anchor = Cursor::new(pos, 0);
                placed = 0;
                anchor
            }
            (None, _) => {
                placed += 1;
                Cursor::new(anchor.position, anchor.tie.saturating_add(placed))
            }
        };
        let id = match &p.api_id {
            Some(api) => item_id(identity, api),
            None => synthetic_id(identity, position, cursor),
        };
        if position.is_none() && cursor <= after {
            // Placed at or before the cursor: the runner has already moved past it on an earlier page.
            continue;
        }
        if cursor <= prev {
            return Err(SourceError::Contract(format!(
                "item {id} has cursor {cursor}, which is not after {prev}"
            )));
        }
        prev = cursor;
        out.push(match p.problem {
            None => Fetched::Ok(Item {
                id,
                cursor,
                payload: raw.to_vec(),
            }),
            Some(reason) => Fetched::Bad {
                id,
                cursor,
                reason,
                raw: Some(raw[..raw.len().min(cfg.max_item_bytes)].to_vec()),
            },
        });
    }
    if out.is_empty() && !elements.is_empty() && elements.len() >= limit {
        return Err(SourceError::Contract(format!(
            "a full page after {after} held only elements already passed"
        )));
    }
    Ok(out)
}

/// One response that came back usable.
struct Got {
    identity_header: Option<Vec<u8>>,
    body: Bytes,
}

/// What one try ended in, when it did not succeed.
enum Try {
    /// Retried: a transport error, a timeout, HTTP 429 or 5xx.
    Again {
        why: String,
        retry_after: Option<String>,
    },
    /// HTTP 401. Retried once with a fresh token when the provider refreshes, else fatal.
    Unauthorized,
    /// Never retried.
    Fatal(SourceError),
}

/// The outcome of [`ItemFetcher::fetch_item`]: one item's body, fetched under the source's retry policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemBody {
    /// The whole body, at most `cap` bytes.
    Fetched(Bytes),
    /// The body is over `cap`. It was never read whole into memory: a declared `Content-Length` over the cap is
    /// refused before any of the body is read, and a body with no length stops being read once it passes the cap.
    /// The value is the declared `Content-Length`, or `None` when the server sent none. Never retried.
    OverCap(Option<u64>),
    /// The fetch failed: an unusable URL, a status that is not retried (any 4xx but 429), or the retry bound spent.
    Failed(String),
}

type Sleep = std::sync::Arc<dyn Fn(Duration) + Send + Sync>;

/// The HTTP transport of an [`HttpApiSource`]: its client (TLS trust, timeout), its token provider, its runtime, and its one
/// attempt loop (ETL-P-004). The list path and [`ItemFetcher::fetch_item`] both run every GET through
/// `with_retry`, so they share the retry bound, the doubling backoff, `Retry-After`, and the rule of what is retried.
///
/// It is blocking, like the source: call it from a blocking thread, never from inside an async task.
pub struct ItemFetcher {
    // Declared before the runtime, so the pool is dropped while the runtime still exists.
    client: Client,
    rt: tokio::runtime::Runtime,
    /// Where each try's bearer token comes from. `None` sends no `Authorization` header.
    token: Option<Arc<dyn TokenProvider>>,
    trusted: bool,
    max_attempts: u32,
    backoff_base: Duration,
    backoff_cap: Duration,
    max_response_bytes: usize,
    /// How a wait between tries is spent. `std::thread::sleep` unless a test sets its own clock.
    sleep: Sleep,
}

impl fmt::Debug for ItemFetcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ItemFetcher")
            .field("client", &self.client)
            .field("token", &self.token)
            .field("trusted", &self.trusted)
            .field("max_attempts", &self.max_attempts)
            .finish_non_exhaustive()
    }
}

impl ItemFetcher {
    /// The transport an `HttpApiSource` with this config would use: the same TLS trust, token provider, timeout, retry
    /// bound and backoff. The config must pass `HttpApiConfig::check`.
    pub fn new(cfg: &HttpApiConfig) -> Result<ItemFetcher, String> {
        cfg.check()?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .map_err(|e| format!("the HTTP runtime did not start: {e}"))?;
        let mut builder = Client::builder()
            .timeout(cfg.timeout)
            .connect_timeout(cfg.timeout.min(Duration::from_secs(10)));
        if let Some(pem) = &cfg.trust_pem {
            builder = builder
                .trust_pem(pem)
                .map_err(|e| format!("trust_pem: {e}"))?;
        }
        if cfg.trust_public_roots {
            builder = builder
                .trust_public_roots()
                .map_err(|e| format!("trust_public_roots: {e}"))?;
        }
        let token: Option<Arc<dyn TokenProvider>> = match (&cfg.token_provider, &cfg.bearer) {
            (Some(p), _) => Some(p.clone()),
            (None, Some(b)) => Some(Arc::new(StaticToken::new(b.expose().clone()))),
            (None, None) => None,
        };
        let client = {
            let _guard = rt.enter();
            builder.build()
        };
        Ok(ItemFetcher {
            max_response_bytes: cfg.max_response_bytes,
            client,
            rt,
            token,
            trusted: cfg.trust_pem.is_some() || cfg.trust_public_roots,
            max_attempts: cfg.max_attempts,
            backoff_base: cfg.backoff_base,
            backoff_cap: cfg.backoff_cap,
            sleep: std::sync::Arc::new(std::thread::sleep),
        })
    }

    /// Spend the waits between tries with `sleep` instead of `std::thread::sleep`, for a test clock.
    pub fn with_sleep(mut self, sleep: impl Fn(Duration) + Send + Sync + 'static) -> ItemFetcher {
        self.sleep = std::sync::Arc::new(sleep);
        self
    }

    /// The one attempt loop (ETL-P-004). `attempt` is one try. A `Try::Again` is retried after
    /// `retry_delay` (the backoff, or the server's `Retry-After`, never above `backoff_cap`) until `max_attempts`
    /// tries are spent, then the call is `SourceError::Unavailable`. A `Try::Fatal` ends it at once. A
    /// `Try::Unauthorized` (HTTP 401) under a provider that refreshes calls `invalidate()` and tries once more with a
    /// fresh token, at once and outside the retry bound. A second 401, or a 401 under a fixed token, ends it.
    fn with_retry<T, Fut>(
        &self,
        what: &str,
        mut attempt: impl FnMut() -> Fut,
    ) -> Result<T, SourceError>
    where
        Fut: std::future::Future<Output = Result<T, Try>>,
    {
        let mut last = String::new();
        let mut refreshed = false;
        let mut n = 0;
        while n < self.max_attempts {
            n += 1;
            match self.rt.block_on(attempt()) {
                Ok(v) => return Ok(v),
                Err(Try::Unauthorized) => match &self.token {
                    Some(p) if p.refreshes() && !refreshed => {
                        p.invalidate();
                        refreshed = true;
                        n -= 1;
                    }
                    _ if refreshed => {
                        return Err(SourceError::Unavailable(format!(
                            "{what}: HTTP 401 again with a fresh token, which is not retried"
                        )))
                    }
                    _ => {
                        return Err(SourceError::Unavailable(format!(
                            "{what}: HTTP 401, which is not retried"
                        )))
                    }
                },
                Err(Try::Fatal(SourceError::Unavailable(m))) => {
                    return Err(SourceError::Unavailable(format!("{what}: {m}")))
                }
                Err(Try::Fatal(other)) => return Err(other),
                Err(Try::Again { why, retry_after }) => {
                    last = why;
                    if n < self.max_attempts {
                        (self.sleep)(retry_delay(
                            self.backoff_base,
                            self.backoff_cap,
                            n,
                            retry_after.as_deref(),
                        ));
                    }
                }
            }
        }
        Err(SourceError::Unavailable(format!(
            "{what} failed {} times, the retry bound: {last}",
            self.max_attempts
        )))
    }

    /// One GET with the retry bound, its body capped at `max_bytes` (over it is fatal). Only GET is ever sent.
    fn get(
        &self,
        url: &str,
        what: &str,
        identity_header: Option<&str>,
        max_bytes: usize,
    ) -> Result<Got, SourceError> {
        let (client, token) = (&self.client, self.token.as_deref());
        self.with_retry(what, || {
            once(client, token, url, identity_header, max_bytes)
        })
    }

    /// One GET of an OData delta page with the retry bound and the 401 fresh-token retry, its body capped at
    /// `max_response_bytes`. A 410 Gone, or a 4xx whose body names `resyncRequired`, is `Gone::Resync`: the token is
    /// refused for good, so it is never retried. Only GET is ever sent, and no error carries the URL.
    ///
    /// `headers` are sent on every try as given, such as Graph's `Prefer`. The client layer sets `traceparent`,
    /// `x-request-id` and `authorization` itself, replacing any of those named here.
    pub(crate) fn get_or_gone(
        &self,
        url: &str,
        what: &str,
        headers: &[(&'static str, &str)],
    ) -> Result<Gone, SourceError> {
        if let Err(e) = check_url(what, url, self.trusted) {
            return Err(SourceError::Contract(e));
        }
        let (client, token, max) = (&self.client, self.token.as_deref(), self.max_response_bytes);
        self.with_retry(what, || once_or_gone(client, token, url, headers, max))
    }

    /// Whether this transport trusts `https`.
    pub(crate) fn trusted(&self) -> bool {
        self.trusted
    }

    /// Fetch one item's body by URL under the source's retry policy (ETL-P-004) and a byte cap (ETL-D-005).
    ///
    /// - The URL follows the source's own rule: `https` with the config's `trust_pem` or `trust_public_roots`, or plain `http` to a
    ///   loopback host only. Any other URL is `Failed` with no request sent.
    /// - A transport error, a timeout, HTTP 429 and 5xx are retried with the doubling backoff, honouring
    ///   `Retry-After` (capped by `backoff_cap`), at most `max_attempts` tries. The bound spent is `Failed`.
    /// - Any other 4xx, a 3xx, or a 1xx is `Failed` at once, with no retry. It never follows a redirect: that is
    ///   [`ItemFetcher::fetch_content`].
    /// - A body over `cap` bytes is `OverCap` and is never read whole into memory. It is not retried.
    ///
    /// Only GET is sent. It is blocking: call it from a blocking thread.
    pub fn fetch_item(&self, url: &str, cap: usize) -> ItemBody {
        if let Err(e) = check_url("the item URL", url, self.trusted) {
            return ItemBody::Failed(e);
        }
        let (client, token) = (&self.client, self.token.as_deref());
        let got = self.with_retry("the item request", || once_item(client, token, url, cap));
        match got {
            Ok(body) => body,
            Err(e) => ItemBody::Failed(e.to_string()),
        }
    }

    /// Fetch one file's body by URL, following one redirect to a host that must not see the bearer token, such as
    /// Microsoft Graph's `/drives/{drive}/items/{item}/content`, which answers 302 with a short-lived
    /// pre-authenticated download URL.
    ///
    /// - `url` follows the rule of [`ItemFetcher::fetch_item`] and is fetched with the bearer under the same attempt
    ///   loop. A 2xx is the body under `cap`, as for `fetch_item`.
    /// - On 301, 302, 303, 307 or 308 the `Location` is fetched once more, with no `Authorization` header, under its
    ///   own attempt loop and the same `cap`. A missing or relative `Location`, one whose scheme is not `url`'s, or one
    ///   that fails the trust rule is `Failed`, and no request is sent to it.
    /// - A second redirect is `Failed`. At most one hop is followed, and the bearer reaches only `url`.
    /// - The `Location` is a bearer capability, like a delta link. No `Failed` string carries it, only
    ///   `source::token_digest` of it.
    ///
    /// Only GET is sent. It is blocking: call it from a blocking thread.
    pub fn fetch_content(&self, url: &str, cap: usize) -> ItemBody {
        if let Err(e) = check_url("the content URL", url, self.trusted) {
            return ItemBody::Failed(e);
        }
        let (client, token) = (&self.client, self.token.as_deref());
        let first = self.with_retry("the content request", || {
            once_content(client, token, url, cap)
        });
        let location =
            match first {
                Ok(First::Body(body)) => return body,
                Ok(First::Redirect(Some(location))) => location,
                Ok(First::Redirect(None)) => return ItemBody::Failed(
                    "the content request was redirected with no Location, so it is not followed"
                        .into(),
                ),
                Err(e) => return ItemBody::Failed(e.to_string()),
            };
        let what = format!("the download {}", token_digest(&location));
        match scheme(&location) {
            None => {
                return ItemBody::Failed(format!(
                    "{what} is not an absolute URL, so it is not followed"
                ))
            }
            Some(s) if Some(&s) != scheme(url).as_ref() => {
                return ItemBody::Failed(format!(
                    "{what} does not keep the content URL's scheme, so it is not followed"
                ))
            }
            Some(_) => {}
        }
        if let Err(e) = check_url(&what, &location, self.trusted) {
            return ItemBody::Failed(e);
        }
        // The hop sends no token: the download URL is pre-authenticated, and its host must never see the bearer. So a
        // 401 from it is not the token's to fix, and no fresh token is asked for.
        let location = location.as_str();
        let got = self.with_retry(&what, || async move {
            once_item(client, None, location, cap)
                .await
                .map_err(|t| match t {
                    Try::Unauthorized => Try::Fatal(SourceError::Unavailable(
                        "HTTP 401, which is not retried".into(),
                    )),
                    other => other,
                })
        });
        match got {
            Ok(body) => body,
            Err(e) => ItemBody::Failed(e.to_string()),
        }
    }
}

/// Fetch one item's body with a one-off transport built from `cfg`. A Melt app that fetches many items keeps an
/// [`ItemFetcher`] (or calls [`HttpApiSource::fetch_item`]) so the connection pool is reused.
pub fn fetch_item(cfg: &HttpApiConfig, url: &str, cap: usize) -> ItemBody {
    match ItemFetcher::new(cfg) {
        Ok(f) => f.fetch_item(url, cap),
        Err(e) => ItemBody::Failed(format!("the config is refused: {e}")),
    }
}

pub struct HttpApiSource {
    cfg: HttpApiConfig,
    http: ItemFetcher,
    /// The epoch learned by the last `identity()`. Not a cursor: the adapter keeps no position.
    identity: Option<String>,
}

impl fmt::Debug for HttpApiSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpApiSource")
            .field("cfg", &self.cfg)
            .field("http", &self.http)
            .field("identity", &self.identity)
            .finish()
    }
}

impl HttpApiSource {
    pub fn new(cfg: HttpApiConfig) -> Result<HttpApiSource, String> {
        let http = ItemFetcher::new(&cfg)?;
        Ok(HttpApiSource {
            cfg,
            http,
            identity: None,
        })
    }

    /// Spend the waits between tries with `sleep` instead of `std::thread::sleep`, for a test clock.
    pub fn with_sleep(mut self, sleep: impl Fn(Duration) + Send + Sync + 'static) -> HttpApiSource {
        self.http = self.http.with_sleep(sleep);
        self
    }

    /// Fetch one item's body by URL through this source's transport and attempt loop. See
    /// [`ItemFetcher::fetch_item`].
    pub fn fetch_item(&self, url: &str, cap: usize) -> ItemBody {
        self.http.fetch_item(url, cap)
    }

    /// Refuses a runner config whose overlap is more than this source allows. Call it before `Runner::run`.
    pub fn check_runner_config(&self, cfg: &Config) -> Result<(), String> {
        check_overlap(self.cfg.max_overlap, cfg.overlap)
    }

    fn list_url(&self, after: Option<Cursor>, limit: usize) -> String {
        let sep = if self.cfg.list_url.contains('?') {
            '&'
        } else {
            '?'
        };
        let limit = limit.clamp(1, self.cfg.page_size);
        match after {
            None => format!("{}{sep}limit={limit}", self.cfg.list_url),
            Some(a) => {
                let mut url = format!(
                    "{}{sep}after={}&limit={limit}",
                    self.cfg.list_url,
                    a.position.max(0)
                );
                if self.cfg.tie_field.is_some() {
                    url.push_str(&format!("&after_tie={}", a.tie.max(0)));
                }
                url
            }
        }
    }

    /// One GET through the shared attempt loop. Only GET is ever sent.
    fn get(&self, url: &str, what: &str) -> Result<Got, SourceError> {
        let header = match &self.cfg.identity {
            IdentitySource::Header(h) => Some(h.as_str()),
            _ => None,
        };
        self.http
            .get(url, what, header, self.cfg.max_response_bytes)
    }

    fn read_identity(&self) -> Result<String, SourceError> {
        match &self.cfg.identity {
            IdentitySource::Fixed(label) => Ok(label.clone()),
            IdentitySource::Header(h) => {
                let got = self.get(&self.list_url(None, 1), "the identity probe")?;
                identity_value(
                    &format!("identity header {h:?}"),
                    got.identity_header.as_deref(),
                )
            }
            IdentitySource::Endpoint { url, field } => {
                let got = self.get(url, "the identity request")?;
                identity_from_json(&got.body, field)
            }
        }
    }

    fn check_epoch(&self, known: &str, now: &str) -> Result<(), SourceError> {
        if known != now {
            return Err(SourceError::Contract(format!(
                "the collection identity changed from {known:?} to {now:?} during the run"
            )));
        }
        Ok(())
    }

    /// One list page, checked against the epoch learned at the start, as raw elements.
    fn page(
        &mut self,
        after: Cursor,
        limit: usize,
    ) -> Result<(String, Vec<Box<RawValue>>), SourceError> {
        let known = match &self.identity {
            Some(k) => k.clone(),
            None => self.identity()?,
        };
        let got = self.get(&self.list_url(Some(after), limit), "the list request")?;
        match &self.cfg.identity {
            IdentitySource::Fixed(_) => {}
            IdentitySource::Header(h) => {
                let now = identity_value(
                    &format!("identity header {h:?} on the list response"),
                    got.identity_header.as_deref(),
                )?;
                self.check_epoch(&known, &now)?;
            }
            IdentitySource::Endpoint { .. } => {
                // Read after the page: a change before or during the list call shows here, so a page from a new
                // stream is never returned under the old epoch.
                let now = self.read_identity()?;
                self.check_epoch(&known, &now)?;
            }
        }
        let elements: Vec<Box<RawValue>> = serde_json::from_slice(&got.body).map_err(|e| {
            SourceError::Unavailable(format!(
                "the list response is not a JSON array of elements (line {}, column {})",
                e.line(),
                e.column()
            ))
        })?;
        Ok((known, elements))
    }

    fn classified(&mut self, after: Cursor, limit: usize) -> Result<Vec<Fetched>, SourceError> {
        let (identity, elements) = self.page(after, limit)?;
        let raws: Vec<&[u8]> = elements.iter().map(|e| e.get().as_bytes()).collect();
        classify_page(
            &identity,
            &raws,
            after,
            limit.clamp(1, self.cfg.page_size),
            &Classify::of(&self.cfg),
        )
    }
}

/// Whether a response status is retried: 429 and every 5xx. Every other non-2xx fails at once.
fn retried_status(status: u16) -> bool {
    status == 429 || (500..600).contains(&status)
}

/// A send error as a try: a timeout or a transport error is retried, anything else is fatal.
fn send_error(e: ClientError) -> Try {
    match e {
        ClientError::Timeout | ClientError::Transport(_) => Try::Again {
            why: e.to_string(),
            retry_after: None,
        },
        other => Try::Fatal(SourceError::Unavailable(other.to_string())),
    }
}

/// The client for one try: the shared pool with the provider's current token, or no token at all. A provider that
/// cannot give a token fails the call: it has its own retry bound.
async fn authed(client: &Client, token: Option<&dyn TokenProvider>) -> Result<Client, Try> {
    match token {
        None => Ok(client.clone()),
        Some(p) => {
            let t = p.token().await.map_err(|e| {
                Try::Fatal(SourceError::Unavailable(format!("no access token: {e}")))
            })?;
            Ok(client.with_bearer(t.expose()))
        }
    }
}

/// One GET's response head, with a retried status and a 401 sent to the attempt loop. Any other status is the
/// caller's to judge.
async fn sent(
    client: &Client,
    token: Option<&dyn TokenProvider>,
    url: &str,
) -> Result<melt_http::ClientResponse, Try> {
    let client = authed(client, token).await?;
    let resp = client.get(url, None).await.map_err(send_error)?;
    let status = resp.status().as_u16();
    if status == 401 {
        return Err(Try::Unauthorized);
    }
    if retried_status(status) {
        return Err(Try::Again {
            why: format!("HTTP {status}"),
            retry_after: resp.header("retry-after").map(str::to_owned),
        });
    }
    Ok(resp)
}

/// One GET's response head, sorted: a retried status, a 401, a fatal one, or a 2xx to read the body of.
async fn head(
    client: &Client,
    token: Option<&dyn TokenProvider>,
    url: &str,
) -> Result<melt_http::ClientResponse, Try> {
    let resp = sent(client, token, url).await?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(Try::Fatal(SourceError::Unavailable(format!(
            "HTTP {status}, which is not retried"
        ))));
    }
    Ok(resp)
}

async fn once(
    client: &Client,
    token: Option<&dyn TokenProvider>,
    url: &str,
    identity_header: Option<&str>,
    max_bytes: usize,
) -> Result<Got, Try> {
    let resp = head(client, token, url).await?;
    let identity_header = identity_header.and_then(|h| {
        resp.response
            .headers()
            .get(h)
            .map(|v| v.as_bytes().to_vec())
    });
    let body = resp.bytes(max_bytes).await.map_err(|e| match e {
        ClientError::TooLarge => Try::Fatal(SourceError::Unavailable(format!(
            "the response body is over max_response_bytes {max_bytes}"
        ))),
        other => send_error(other),
    })?;
    Ok(Got {
        identity_header,
        body,
    })
}

/// What a delta GET returned: the page body, or the provider's refusal of the token.
pub(crate) enum Gone {
    Body(Bytes),
    Resync(String),
}

/// Whether a refused response asks for a resync: OData `resyncRequired` (`resyncChangesApplyDifferences` and the
/// other `resync...` codes Graph sends with a 410).
fn names_resync(body: &[u8]) -> bool {
    String::from_utf8_lossy(body)
        .to_ascii_lowercase()
        .contains("resync")
}

/// One try of a delta GET. 401, 429 and 5xx go to the attempt loop as for any GET. 410, and a 4xx naming a resync,
/// end in `Gone::Resync`. Any other non-2xx is fatal.
async fn once_or_gone(
    client: &Client,
    token: Option<&dyn TokenProvider>,
    url: &str,
    headers: &[(&'static str, &str)],
    max_bytes: usize,
) -> Result<Gone, Try> {
    let client = authed(client, token).await?;
    let mut req = melt_http::request(Method::GET, url, melt_http::empty()).map_err(send_error)?;
    for (name, value) in headers {
        let value = HeaderValue::from_str(value).map_err(|_| {
            Try::Fatal(SourceError::Contract(format!(
                "the {name} header value is not a legal HTTP header value"
            )))
        })?;
        req.headers_mut().insert(*name, value);
    }
    let resp = client.send(req, None).await.map_err(send_error)?;
    let status = resp.status().as_u16();
    if status == 401 {
        return Err(Try::Unauthorized);
    }
    if retried_status(status) {
        return Err(Try::Again {
            why: format!("HTTP {status}"),
            retry_after: resp.header("retry-after").map(str::to_owned),
        });
    }
    if (400..500).contains(&status) {
        // Only a small error body is read, to look for a resync code.
        let body = resp.bytes(64 * 1024).await.unwrap_or_default();
        if status == 410 || names_resync(&body) {
            return Ok(Gone::Resync(format!(
                "HTTP {status}: the provider refused the token"
            )));
        }
        return Err(Try::Fatal(SourceError::Unavailable(format!(
            "HTTP {status}, which is not retried"
        ))));
    }
    if !(200..300).contains(&status) {
        return Err(Try::Fatal(SourceError::Unavailable(format!(
            "HTTP {status}, which is not retried"
        ))));
    }
    let body = resp.bytes(max_bytes).await.map_err(|e| match e {
        ClientError::TooLarge => Try::Fatal(SourceError::Unavailable(format!(
            "the response body is over max_response_bytes {max_bytes}"
        ))),
        other => send_error(other),
    })?;
    Ok(Gone::Body(body))
}

/// One try of an item fetch. A body over `cap` is a final `OverCap`, never retried.
async fn once_item(
    client: &Client,
    token: Option<&dyn TokenProvider>,
    url: &str,
    cap: usize,
) -> Result<ItemBody, Try> {
    let resp = head(client, token, url).await?;
    item_body(resp, cap).await
}

/// A 2xx response's body under `cap`. Over it is a final `OverCap`, never retried.
async fn item_body(resp: melt_http::ClientResponse, cap: usize) -> Result<ItemBody, Try> {
    let declared = resp
        .header("content-length")
        .and_then(|v| v.trim().parse::<u64>().ok());
    if declared.is_some_and(|n| n > cap as u64) {
        // Refused on the declared length, before any of the body is read.
        return Ok(ItemBody::OverCap(declared));
    }
    match resp.bytes(cap).await {
        Ok(body) => Ok(ItemBody::Fetched(body)),
        // The limit stops the read once it passes `cap`, so the body is never held whole.
        Err(ClientError::TooLarge) => Ok(ItemBody::OverCap(declared)),
        Err(other) => Err(send_error(other)),
    }
}

/// The redirect statuses `fetch_content` follows, once.
const REDIRECTS: [u16; 5] = [301, 302, 303, 307, 308];

/// What the first GET of `fetch_content` ended in: a body, or a redirect with its `Location`, if any.
enum First {
    Body(ItemBody),
    Redirect(Option<String>),
}

/// One try of the first GET of `fetch_content`. A redirect status is returned with its `Location`. Any other
/// non-2xx is fatal, as for `fetch_item`.
async fn once_content(
    client: &Client,
    token: Option<&dyn TokenProvider>,
    url: &str,
    cap: usize,
) -> Result<First, Try> {
    let resp = sent(client, token, url).await?;
    let status = resp.status().as_u16();
    if REDIRECTS.contains(&status) {
        return Ok(First::Redirect(resp.header("location").map(str::to_owned)));
    }
    if !(200..300).contains(&status) {
        return Err(Try::Fatal(SourceError::Unavailable(format!(
            "HTTP {status}, which is not retried"
        ))));
    }
    item_body(resp, cap).await.map(First::Body)
}

/// The lowercased scheme of an absolute URL, or `None` when `url` is relative.
fn scheme(url: &str) -> Option<String> {
    let (scheme, _) = url.split_once("://")?;
    let mut chars = scheme.chars();
    let usable = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c));
    usable.then(|| scheme.to_ascii_lowercase())
}

impl Source for HttpApiSource {
    fn key(&self) -> String {
        format!("http:{}", escape_component(&self.cfg.name))
    }

    fn identity(&mut self) -> Result<String, SourceError> {
        self.identity = None;
        let id = self.read_identity()?;
        self.identity = Some(id.clone());
        Ok(id)
    }

    fn fetch_after(&mut self, after: Cursor, limit: usize) -> Result<Vec<Fetched>, SourceError> {
        self.classified(after, limit)
    }

    fn enumerate_after(
        &mut self,
        after: Cursor,
        limit: usize,
    ) -> Result<Vec<(String, Cursor)>, SourceError> {
        Ok(self
            .classified(after, limit)?
            .into_iter()
            .map(|f| (f.id().to_string(), f.cursor()))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(url: &str) -> HttpApiConfig {
        HttpApiConfig::new("docs", url, IdentitySource::Fixed("v1".into()))
    }

    fn classify() -> Classify {
        Classify {
            id_field: "id".into(),
            position_field: "position".into(),
            tie_field: None,
            max_item_bytes: 64,
        }
    }

    #[test]
    fn config_check_refuses_what_cannot_run_safely() {
        assert!(cfg("http://127.0.0.1:8080/items").check().is_ok());
        assert!(cfg("http://localhost/items").check().is_ok());
        assert!(cfg("http://[::1]:9/items").check().is_ok());
        let refused = |c: HttpApiConfig, needle: &str| {
            let e = c.check().expect_err(needle);
            assert!(e.contains(needle), "{e:?} should name {needle:?}");
        };
        refused(cfg(""), "must not be empty");
        refused(cfg("ftp://127.0.0.1/items"), "http or https");
        refused(cfg("http://api.example.com/items"), "not loopback");
        refused(cfg("https://api.example.com/items"), "trust_pem");
        refused(
            HttpApiConfig {
                page_size: 0,
                ..cfg("http://127.0.0.1/items")
            },
            "page_size",
        );
        refused(
            HttpApiConfig {
                timeout: Duration::ZERO,
                ..cfg("http://127.0.0.1/items")
            },
            "timeout",
        );
        refused(
            HttpApiConfig {
                max_attempts: 0,
                ..cfg("http://127.0.0.1/items")
            },
            "max_attempts",
        );
        refused(
            HttpApiConfig {
                max_overlap: MAX_OVERLAP_CEILING + 1,
                ..cfg("http://127.0.0.1/items")
            },
            "max_overlap",
        );
        refused(
            HttpApiConfig::new(
                "docs",
                "http://127.0.0.1/items",
                IdentitySource::Fixed("".into()),
            ),
            "label",
        );
        refused(
            HttpApiConfig::new(
                "docs",
                "http://127.0.0.1/items",
                IdentitySource::Endpoint {
                    url: "http://api.example.com/id".into(),
                    field: "v".into(),
                },
            ),
            "not loopback",
        );
        let trusted = HttpApiConfig {
            trust_pem: Some(b"pem".to_vec()),
            ..cfg("https://api.example.com/items")
        };
        assert!(
            trusted.check().is_ok(),
            "https with a PEM authority is allowed"
        );
        let plain_with_pem = HttpApiConfig {
            trust_pem: Some(b"pem".to_vec()),
            ..cfg("http://api.example.com/items")
        };
        assert!(
            plain_with_pem.check().is_err(),
            "a PEM authority does not make plain http safe"
        );
    }

    #[test]
    fn config_check_takes_public_roots_alone_and_refuses_both_trust_options() {
        let public = HttpApiConfig {
            trust_public_roots: true,
            ..cfg("https://api.example.com/items")
        };
        assert_eq!(public.check(), Ok(()));
        let both = HttpApiConfig {
            trust_pem: Some(b"pem".to_vec()),
            trust_public_roots: true,
            ..cfg("https://api.example.com/items")
        };
        let e = both.check().unwrap_err();
        assert!(
            e.contains("trust_pem") && e.contains("trust_public_roots"),
            "{e}"
        );
        let plain = HttpApiConfig {
            trust_public_roots: true,
            ..cfg("http://api.example.com/items")
        };
        assert!(
            plain.check().is_err(),
            "public roots do not make plain http safe"
        );
        let fetcher = ItemFetcher::new(&public).expect("a public-roots fetcher builds");
        assert!(fetcher.trusted());
    }

    #[test]
    fn keys_escape_the_name_and_item_ids_carry_the_identity() {
        let s = HttpApiSource::new(HttpApiConfig {
            name: "a:b|c%".into(),
            ..cfg("http://127.0.0.1/items")
        })
        .unwrap();
        assert_eq!(s.key(), "http:a%3Ab%7Cc%25");
        assert_eq!(item_id("v1", "42"), "v1:42");
        assert_ne!(item_id("v1", "42"), item_id("v2", "42"));
        assert_ne!(item_id("a:b", "c"), item_id("a", "b:c"));
        assert_eq!(synthetic_id("v1", Some(7), Cursor::new(7, 0)), "v1:pos7");
        assert_eq!(synthetic_id("v1", None, Cursor::new(7, 1)), "v1:pos7.1");
    }

    #[test]
    fn backoff_doubles_to_the_cap() {
        let base = Duration::from_millis(100);
        let cap = Duration::from_millis(1000);
        let got: Vec<u128> = (1..=6).map(|r| backoff(base, cap, r).as_millis()).collect();
        assert_eq!(got, [100, 200, 400, 800, 1000, 1000]);
        assert_eq!(backoff(base, cap, 200), cap, "a huge retry count saturates");
    }

    #[test]
    fn retry_after_is_honoured_and_capped() {
        let base = Duration::from_millis(100);
        let cap = Duration::from_secs(5);
        assert_eq!(retry_delay(base, cap, 1, Some("2")), Duration::from_secs(2));
        assert_eq!(retry_delay(base, cap, 1, Some("3600")), cap);
        assert_eq!(
            retry_delay(base, cap, 2, Some("Wed, 21 Oct 2015 07:28:00 GMT")),
            Duration::from_millis(200),
            "an HTTP date falls back to the backoff"
        );
        assert_eq!(retry_delay(base, cap, 3, None), Duration::from_millis(400));
        assert_eq!(parse_retry_after(" 7 "), Some(Duration::from_secs(7)));
        assert_eq!(parse_retry_after("-1"), None);
    }

    #[test]
    fn identity_values_are_never_empty_absent_or_binary() {
        assert_eq!(identity_value("h", Some(b"gen-7")).unwrap(), "gen-7");
        for bad in [
            None,
            Some(&b""[..]),
            Some(&b"  "[..]),
            Some(&b"\xff\xfe"[..]),
        ] {
            assert!(matches!(
                identity_value("h", bad),
                Err(SourceError::Unavailable(_))
            ));
        }
        assert_eq!(
            identity_from_json(br#"{"generation": 12}"#, "generation").unwrap(),
            "12"
        );
        assert_eq!(
            identity_from_json(br#"{"generation": "g-3"}"#, "generation").unwrap(),
            "g-3"
        );
        for bad in [
            &br#"{"generation": ""}"#[..],
            br#"{}"#,
            b"nope",
            br#"{"generation": null}"#,
        ] {
            assert!(matches!(
                identity_from_json(bad, "generation"),
                Err(SourceError::Unavailable(_))
            ));
        }
    }

    #[test]
    fn elements_classify_into_good_and_bad() {
        let els: Vec<&[u8]> = vec![
            br#"{"id":"a","position":1}"#,
            br#"{"position":2}"#,
            br#"{"id":"c","position":"x"}"#,
            br#"{"id":"d","position":4,"blob":"0123456789012345678901234567890123456789012345678901234567890"}"#,
            br#"{"id":5,"position":5}"#,
            br#"[1,2]"#,
            br#"{"id":"g","position":7}"#,
        ];
        let got = classify_page("v1", &els, Cursor::START, 100, &classify()).unwrap();
        assert_eq!(got.len(), 7);
        assert!(
            matches!(&got[0], Fetched::Ok(i) if i.id == "v1:a" && i.cursor == Cursor::new(1, 0) && i.payload == els[0])
        );
        assert!(
            matches!(&got[1], Fetched::Bad { id, cursor, reason, .. } if id == "v1:pos2" && *cursor == Cursor::new(2, 0) && reason.contains("\"id\""))
        );
        assert!(
            matches!(&got[2], Fetched::Bad { id, cursor, reason, .. } if id == "v1:c" && *cursor == Cursor::new(2, 1) && reason.contains("\"position\"")),
            "no usable position: placed just after the previous element, {:?}",
            got[2]
        );
        match &got[3] {
            Fetched::Bad {
                id, reason, raw, ..
            } => {
                assert_eq!(id, "v1:d");
                assert!(reason.contains("max_item_bytes"));
                assert_eq!(raw.as_deref(), Some(&els[3][..64]), "raw is truncated");
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(&got[4], Fetched::Ok(i) if i.id == "v1:5"));
        assert!(
            matches!(&got[5], Fetched::Bad { id, cursor, .. } if id == "v1:pos5.1" && *cursor == Cursor::new(5, 1))
        );
        assert!(matches!(&got[6], Fetched::Ok(i) if i.cursor == Cursor::new(7, 0)));
    }

    #[test]
    fn placed_elements_already_passed_are_skipped_on_the_next_page() {
        let els: Vec<&[u8]> = vec![br#"{"id":"x"}"#, br#"{"id":"b","position":6}"#];
        let got = classify_page("v1", &els, Cursor::new(5, 1), 100, &classify()).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id(), "v1:b");
        let only: Vec<&[u8]> = vec![br#"{"id":"x"}"#];
        assert!(
            classify_page("v1", &only, Cursor::new(5, 1), 100, &classify())
                .unwrap()
                .is_empty()
        );
        assert!(
            matches!(
                classify_page("v1", &only, Cursor::new(5, 1), 1, &classify()),
                Err(SourceError::Contract(_))
            ),
            "a full page of passed elements is not the end of the stream"
        );
    }

    #[test]
    fn order_violations_are_contract_errors() {
        for (els, after) in [
            (
                vec![
                    &br#"{"id":"a","position":3}"#[..],
                    br#"{"id":"b","position":2}"#,
                ],
                Cursor::START,
            ),
            (
                vec![
                    &br#"{"id":"a","position":3}"#[..],
                    br#"{"id":"b","position":3}"#,
                ],
                Cursor::START,
            ),
            (vec![&br#"{"id":"a","position":3}"#[..]], Cursor::new(3, 0)),
            (vec![&br#"{"id":"a","position":2}"#[..]], Cursor::new(3, 0)),
        ] {
            assert!(matches!(
                classify_page("v1", &els, after, 100, &classify()),
                Err(SourceError::Contract(_))
            ));
        }
    }

    #[test]
    fn the_bearer_token_never_shows_in_debug_output() {
        let s = HttpApiSource::new(HttpApiConfig {
            bearer: Some(Redacted::new("tok-SECRET-123".into())),
            ..cfg("http://127.0.0.1/items")
        })
        .unwrap();
        let shown = format!("{s:?}");
        assert!(!shown.contains("tok-SECRET-123"), "{shown}");
        assert!(shown.contains("HttpApiSource"));
    }

    #[test]
    fn the_adapter_asks_with_the_cursor_it_was_given() {
        let s = HttpApiSource::new(cfg("http://127.0.0.1/items?kind=doc")).unwrap();
        assert_eq!(
            s.list_url(Some(Cursor::new(42, 3)), 10),
            "http://127.0.0.1/items?kind=doc&after=42&limit=10"
        );
        let tied = HttpApiSource::new(HttpApiConfig {
            tie_field: Some("seq".into()),
            ..cfg("http://127.0.0.1/items")
        })
        .unwrap();
        assert_eq!(
            tied.list_url(Some(Cursor::new(42, 3)), 1000),
            "http://127.0.0.1/items?after=42&limit=100&after_tie=3"
        );
    }
}

#[cfg(test)]
mod overlap {
    use super::*;

    fn source(max_overlap: i64) -> HttpApiSource {
        HttpApiSource::new(HttpApiConfig {
            max_overlap,
            ..HttpApiConfig::new(
                "docs",
                "http://127.0.0.1/items",
                IdentitySource::Fixed("v1".into()),
            )
        })
        .unwrap()
    }

    fn with_overlap(overlap: i64) -> Config {
        Config {
            overlap,
            ..Config::new("k")
        }
    }

    #[test]
    fn the_runner_overlap_is_bounded_by_max_overlap() {
        let s = source(5);
        assert!(s.check_runner_config(&with_overlap(0)).is_ok());
        assert!(s.check_runner_config(&with_overlap(5)).is_ok());
        let e = s.check_runner_config(&with_overlap(6)).unwrap_err();
        assert!(e.contains("max_overlap"), "{e}");
    }

    #[test]
    fn the_default_allows_no_overlap() {
        let s = source(0);
        assert!(s.check_runner_config(&with_overlap(0)).is_ok());
        assert!(s.check_runner_config(&with_overlap(1)).is_err());
    }

    #[test]
    fn the_ceiling_is_a_named_constant() {
        assert!(HttpApiSource::new(HttpApiConfig {
            max_overlap: MAX_OVERLAP_CEILING,
            ..HttpApiConfig::new("d", "http://127.0.0.1/i", IdentitySource::Fixed("v".into()))
        })
        .is_ok());
        assert!(HttpApiSource::new(HttpApiConfig {
            max_overlap: MAX_OVERLAP_CEILING + 1,
            ..HttpApiConfig::new("d", "http://127.0.0.1/i", IdentitySource::Fixed("v".into()))
        })
        .is_err());
    }
}
