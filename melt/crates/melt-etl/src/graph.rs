//! The Microsoft Graph drive delta source (blueprint ETL-A-001, ETL-P-002, ETL-P-003, ETL-P-004, ETL-P-005,
//! ETL-P-006, ETL-D-006, ETL-X-006, ETL-X-007).
//!
//! It reads `/drives/{id}/root/delta`, an OData v4 delta feed, through the same `melt_http::Client` and attempt loop
//! as `http::HttpApiSource`. It implements `TokenSource`, and `Runner::run_tokens` drives it:
//!
//! - With no committed token it starts a full round at `{base}/drives/{id}/root/delta`. Within a round it follows
//!   `@odata.nextLink`, and the runner commits each page's nextLink, so a large first sync spreads across runs under
//!   the run budget (ETL-X-007). The round ends with `@odata.deltaLink`, which the runner commits too. The next run
//!   sends it and gets only what changed since.
//! - The cursor is the provider's token, an item-level cursor ETL-X-006 allows: it names a point in the server-held
//!   change stream, not a page index. It cannot be compared, so the journal meets ETL-P-002 with its own commit
//!   sequence (`Runner::run_tokens`, `docs/decisions.md`, 2026-11-13).
//! - The item id is `<drive id>:<item id>:<cTag or eTag>`, each part escaped like a stream key. A changed file is a
//!   new raw row, and a replayed page is absorbed by the sink's unique key (ETL-P-003, ETL-P-005). A deleted item
//!   lands as an item: its payload is the element with its `deleted` facet. Graph may send a deleted item with no tag,
//!   so its version is then `deleted`. Any other element with no id or no tag, or over `max_item_bytes`, is
//!   `Fetched::Bad`, and `Config.poison` decides (ETL-D-006).
//! - The epoch is the drive id plus a resync generation the journal records (ETL-P-004). A 410 Gone, or an error
//!   naming `resyncRequired`, is `TokenError::Resync`: the runner fails the run as `SourceError::Contract`, commits
//!   nothing of that response, and records the resync. The next run opens a new epoch and starts a full round.
//! - Overlap is refused (`check_runner_config`): a token has no position to step back from. The delta feed returns
//!   every change since the token, and a replayed token is absorbed by the version-keyed item id, so ETL-D-005's
//!   optional overlap window is not used. Replaying a token returns the current state of each changed item, not every
//!   intermediate version (the limit of ETL-P-006 for a delta feed).
//! - Every request is a `GET` through the attempt loop: bounded retries on transport errors, 429 and 5xx with
//!   `Retry-After` capped by `backoff_cap`, and one fresh-token retry on a 401 under a provider that refreshes.
//!   A nextLink or deltaLink must keep the base URL's scheme, host and port, so a page cannot send the bearer token
//!   elsewhere. No error, log or ledger row carries a link: only `source::token_digest`.
//! - Every delta GET (the start URL, each nextLink and each deltaLink) carries `Prefer: <GraphDeltaConfig.prefer>`,
//!   by default [`GRAPH_DELTA_PREFER`], `deltashowsharingchanges, hierarchicalsharing`. A SharePoint library the app
//!   reads through a grant by list or by item (`Sites.Selected` with `Lists.SelectedOperations.Selected` or
//!   `ListItems.SelectedOperations.Selected`) answers a delta round without it with the drive root alone, which looks
//!   like an empty library. With it the round lists every item the app may read. `prefer: None` sends no `Prefer`.
//!   With the header the feed leaves the drive root item out. The source does not invent one: a caller that rebuilds
//!   paths reads the root id from [`GraphDeltaSource::root_item_id`] (carbonext finding of 2026-12-14,
//!   `docs/decisions.md`).
//! - Reconciliation level 3 (`TokenSource::enumerate_round`) is refused with a clear error. Levels 1 and 2 hold.
//! - `fetch_content` downloads one item's file through `/drives/{id}/items/{item}/content`. Graph answers 302 to a
//!   short-lived pre-authenticated URL on another host. It is followed once, with no bearer token
//!   (`ItemFetcher::fetch_content`), and no error carries it, only its digest. Neither GET carries `Prefer`.
//!
//! It is blocking, like `HttpApiSource`: call it from a blocking thread, never from inside an async task.

use crate::config::{escape_component, Config};
use crate::http::{Gone, HttpApiConfig, IdentitySource, ItemBody, ItemFetcher};
use crate::source::{
    token_digest, Continuation, Cursor, Fetched, Item, SourceError, TokenError, TokenPage,
    TokenSource,
};
use melt_http::{check_url, TokenProvider};
use serde_json::value::RawValue;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// The version of a deleted item that carries no tag.
pub const DELETED_VERSION: &str = "deleted";

/// The `Prefer` value every delta GET sends by default. Without it, a library granted by list or by item lists only
/// the drive root (`docs/decisions.md`, 2026-12-14).
pub const GRAPH_DELTA_PREFER: &str = "deltashowsharingchanges, hierarchicalsharing";

pub struct GraphDeltaConfig {
    /// A label for the stream, used in the stream key.
    pub name: String,
    /// The Graph root, such as `https://graph.microsoft.com/v1.0`. Every link the feed returns must keep its scheme,
    /// host and port.
    pub base_url: String,
    pub drive_id: String,
    /// Where each request's bearer token comes from, such as `melt_http::oauth::ClientCredentials`.
    pub token_provider: Arc<dyn TokenProvider>,
    /// The certificate authorities trusted for `https`, as PEM. There are no operating system roots; the one
    /// exception is the opt-in `trust_public_roots`, which this excludes.
    pub trust_pem: Option<Vec<u8>>,
    /// Trust the Mozilla root set compiled into melt-http for `https` to Microsoft Graph
    /// (`melt_http::ClientBuilder::trust_public_roots`). Off by default. Exclusive with `trust_pem`: `check()` refuses
    /// both, through `HttpApiConfig::check`.
    pub trust_public_roots: bool,
    /// Sent as `$top` on the first request of a full round. `None` leaves the page size to Graph.
    pub page_size: Option<usize>,
    /// Sent as the `Prefer` header on every delta GET: the start URL, each nextLink and each deltaLink. `new()` sets
    /// [`GRAPH_DELTA_PREFER`]. `None` sends no `Prefer`. `fetch_content` and `root_item_id` never send it.
    pub prefer: Option<String>,
    pub timeout: Duration,
    pub max_attempts: u32,
    pub backoff_base: Duration,
    pub backoff_cap: Duration,
    pub max_response_bytes: usize,
    pub max_item_bytes: usize,
}

impl GraphDeltaConfig {
    pub fn new(
        name: &str,
        base_url: &str,
        drive_id: &str,
        token_provider: Arc<dyn TokenProvider>,
    ) -> GraphDeltaConfig {
        GraphDeltaConfig {
            name: name.into(),
            base_url: base_url.trim_end_matches('/').into(),
            drive_id: drive_id.into(),
            token_provider,
            trust_pem: None,
            trust_public_roots: false,
            page_size: None,
            prefer: Some(GRAPH_DELTA_PREFER.to_string()),
            timeout: Duration::from_secs(30),
            max_attempts: 5,
            backoff_base: Duration::from_millis(200),
            backoff_cap: Duration::from_secs(30),
            max_response_bytes: 16 * 1024 * 1024,
            max_item_bytes: 1024 * 1024,
        }
    }

    fn http(&self) -> HttpApiConfig {
        HttpApiConfig {
            token_provider: Some(self.token_provider.clone()),
            trust_pem: self.trust_pem.clone(),
            trust_public_roots: self.trust_public_roots,
            timeout: self.timeout,
            max_attempts: self.max_attempts,
            backoff_base: self.backoff_base,
            backoff_cap: self.backoff_cap,
            max_response_bytes: self.max_response_bytes,
            max_item_bytes: self.max_item_bytes,
            ..HttpApiConfig::new(
                &self.name,
                &self.base_url,
                IdentitySource::Fixed(self.drive_id.clone()),
            )
        }
    }

    /// Refuses a config the source cannot run safely.
    pub fn check(&self) -> Result<(), String> {
        if self.drive_id.trim().is_empty() {
            return Err("drive_id must not be empty".into());
        }
        if self.base_url.contains(['?', '#']) {
            return Err("base_url must not have a query or a fragment".into());
        }
        if origin(&self.base_url).is_none() {
            return Err("base_url has no scheme and host".into());
        }
        if self
            .page_size
            .is_some_and(|n| n == 0 || n > crate::http::MAX_PAGE_SIZE)
        {
            return Err(format!(
                "page_size must be 1 to {}",
                crate::http::MAX_PAGE_SIZE
            ));
        }
        if let Some(p) = &self.prefer {
            if p.trim().is_empty() {
                return Err("prefer must not be empty: set None to send no Prefer header".into());
            }
            // An HTTP header value: visible ASCII, space and tab. CR, LF and every other control byte are refused.
            if !p.bytes().all(|b| b == b'\t' || (b' '..=b'~').contains(&b)) {
                return Err(
                    "prefer holds a byte that is not legal in an HTTP header value, such as CR or LF".into(),
                );
            }
        }
        self.http().check()
    }
}

impl fmt::Debug for GraphDeltaConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GraphDeltaConfig")
            .field("name", &self.name)
            .field("base_url", &self.base_url)
            .field("drive_id", &self.drive_id)
            .field("token_provider", &self.token_provider)
            .field("trusted", &self.trust_pem.is_some())
            .field("trust_public_roots", &self.trust_public_roots)
            .field("page_size", &self.page_size)
            .field("prefer", &self.prefer)
            .finish_non_exhaustive()
    }
}

/// `scheme://authority` of a URL, lowercased, or `None` when it has neither.
fn origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if scheme.is_empty() || authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some(format!("{scheme}://{authority}").to_ascii_lowercase())
}

/// One path segment, percent-encoded. Graph drive ids hold `!`, which a path keeps as is.
fn segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~!".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `<drive id>:<item id>:<version>`, each part escaped so none can forge the separator.
pub fn item_id(drive_id: &str, item: &str, version: &str) -> String {
    format!(
        "{}:{}:{}",
        escape_component(drive_id),
        escape_component(item),
        escape_component(version)
    )
}

/// The id of an element with no usable version: its item id when it has one, else a digest of its bytes. The same
/// element replayed gets the same id, so quarantine absorbs it.
fn bad_id(drive_id: &str, item: Option<&str>, raw: &[u8]) -> String {
    match item {
        Some(i) => format!(
            "{}:{}:unversioned",
            escape_component(drive_id),
            escape_component(i)
        ),
        None => {
            let h = Sha256::digest(raw);
            let hex: String = h.iter().take(8).map(|b| format!("{b:02x}")).collect();
            format!("{}:noid-{hex}", escape_component(drive_id))
        }
    }
}

fn text(obj: &serde_json::Map<String, Value>, field: &str) -> Option<String> {
    match obj.get(field) {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

/// One element of a delta page as a fetched item. The cursor is a placeholder: the runner stamps its own.
pub fn classify_element(drive_id: &str, raw: &[u8], max_item_bytes: usize) -> Fetched {
    let bad = |id: String, reason: String| Fetched::Bad {
        id,
        cursor: Cursor::START,
        reason,
        raw: Some(raw[..raw.len().min(max_item_bytes)].to_vec()),
    };
    let obj = match serde_json::from_slice::<Value>(raw) {
        Ok(Value::Object(o)) => o,
        _ => {
            return bad(
                bad_id(drive_id, None, raw),
                "the element is not a JSON object".into(),
            )
        }
    };
    let item = text(&obj, "id");
    let deleted = obj.get("deleted").is_some_and(|d| !d.is_null());
    let version = text(&obj, "cTag")
        .or_else(|| text(&obj, "eTag"))
        .or_else(|| deleted.then(|| DELETED_VERSION.to_string()));
    let mut problems = Vec::new();
    if item.is_none() {
        problems.push("field \"id\" is missing or not a usable id".to_string());
    }
    if version.is_none() {
        problems.push("the element has no cTag or eTag".to_string());
    }
    if raw.len() > max_item_bytes {
        problems.push(format!(
            "the element is {} bytes, over max_item_bytes {max_item_bytes}",
            raw.len()
        ));
    }
    match (item, version, problems.is_empty()) {
        (Some(i), Some(v), true) => Fetched::Ok(Item {
            id: item_id(drive_id, &i, &v),
            cursor: Cursor::START,
            payload: raw.to_vec(),
        }),
        (item, _, _) => bad(bad_id(drive_id, item.as_deref(), raw), problems.join("; ")),
    }
}

/// A delta page as the provider sends it: `value`, and one of `@odata.nextLink` or `@odata.deltaLink`.
struct Page {
    value: Vec<Box<RawValue>>,
    next_link: Option<String>,
    delta_link: Option<String>,
}

fn parse_page(body: &[u8]) -> Result<Page, SourceError> {
    let unusable = |line: usize, column: usize| {
        SourceError::Unavailable(format!(
            "the delta response is not an OData page (line {line}, column {column})"
        ))
    };
    let fields: HashMap<String, Box<RawValue>> =
        serde_json::from_slice(body).map_err(|e| unusable(e.line(), e.column()))?;
    let link = |name: &str| -> Result<Option<String>, SourceError> {
        match fields.get(name) {
            None => Ok(None),
            Some(raw) => serde_json::from_str::<String>(raw.get())
                .map(Some)
                .map_err(|_| SourceError::Contract(format!("{name} is not a string"))),
        }
    };
    let value = match fields.get("value") {
        None => Vec::new(),
        Some(raw) => serde_json::from_str::<Vec<Box<RawValue>>>(raw.get()).map_err(|_| {
            SourceError::Unavailable("the delta response's value is not a JSON array".into())
        })?,
    };
    Ok(Page {
        value,
        next_link: link("@odata.nextLink")?,
        delta_link: link("@odata.deltaLink")?,
    })
}

pub struct GraphDeltaSource {
    cfg: GraphDeltaConfig,
    http: ItemFetcher,
    origin: String,
}

impl fmt::Debug for GraphDeltaSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GraphDeltaSource")
            .field("cfg", &self.cfg)
            .finish_non_exhaustive()
    }
}

impl GraphDeltaSource {
    pub fn new(cfg: GraphDeltaConfig) -> Result<GraphDeltaSource, String> {
        cfg.check()?;
        let http = ItemFetcher::new(&cfg.http())?;
        let origin = origin(&cfg.base_url).ok_or("base_url has no scheme and host")?;
        Ok(GraphDeltaSource { cfg, http, origin })
    }

    /// Spend the waits between tries with `sleep` instead of `std::thread::sleep`, for a test clock.
    pub fn with_sleep(
        mut self,
        sleep: impl Fn(Duration) + Send + Sync + 'static,
    ) -> GraphDeltaSource {
        self.http = self.http.with_sleep(sleep);
        self
    }

    /// Refuses a runner config with any overlap: a token has no position to step back from. Call it before
    /// `Runner::run_tokens`, which refuses it too.
    pub fn check_runner_config(&self, cfg: &Config) -> Result<(), String> {
        if cfg.overlap != 0 {
            return Err(format!(
                "Config.overlap {} is refused: a delta token has no position to step back from, so overlap must be 0",
                cfg.overlap
            ));
        }
        Ok(())
    }

    /// The first request of a full round.
    pub fn start_url(&self) -> String {
        let mut url = format!(
            "{}/drives/{}/root/delta",
            self.cfg.base_url,
            segment(&self.cfg.drive_id)
        );
        if let Some(n) = self.cfg.page_size {
            url.push_str(&format!("?$top={n}"));
        }
        url
    }

    /// The `/content` URL of a drive item: `{base_url}/drives/{drive_id}/items/{item_id}/content`, each id escaped
    /// as one path segment.
    pub fn content_url(&self, item_id: &str) -> String {
        format!(
            "{}/drives/{}/items/{}/content",
            self.cfg.base_url,
            segment(&self.cfg.drive_id),
            segment(item_id)
        )
    }

    /// The drive root: `{base_url}/drives/{drive_id}/root`, the drive id escaped as one path segment.
    pub fn root_url(&self) -> String {
        format!(
            "{}/drives/{}/root",
            self.cfg.base_url,
            segment(&self.cfg.drive_id)
        )
    }

    /// The drive root item's id. The delta feed leaves the root out when it is asked for sharing changes (the default
    /// [`GraphDeltaConfig::prefer`]), so a caller that rebuilds paths reads it here. It GETs
    /// [`GraphDeltaSource::root_url`] through the same attempt loop and trust rule as the delta GETs: bounded retries,
    /// `Retry-After` capped by `backoff_cap`, one fresh-token retry on a 401, and the body capped at
    /// `max_response_bytes`. It sends no `Prefer`. No error carries the URL.
    pub fn root_item_id(&self) -> Result<String, SourceError> {
        let what = "the drive root request";
        let body = match self.http.get_or_gone(&self.root_url(), what, &[])? {
            Gone::Body(b) => b,
            Gone::Resync(_) => {
                return Err(SourceError::Unavailable(format!(
                    "{what}: the provider refused it"
                )))
            }
        };
        match serde_json::from_slice::<Value>(&body) {
            Ok(Value::Object(o)) => text(&o, "id").ok_or_else(|| {
                SourceError::Contract(format!("{what}: the root item has no usable \"id\""))
            }),
            _ => Err(SourceError::Unavailable(format!(
                "{what}: the response is not a JSON object"
            ))),
        }
    }

    /// Download a drive item's file. `item_id` is the Graph item id, the element's `id`, not the melt item id. It
    /// GETs [`GraphDeltaSource::content_url`] with the provider's token, and follows Graph's 302 to the
    /// pre-authenticated download URL once, with no bearer (`ItemFetcher::fetch_content`). A body over `cap` is
    /// `ItemBody::OverCap`. No `ItemBody::Failed` string carries the download URL, only its digest.
    pub fn fetch_content(&self, item_id: &str, cap: usize) -> ItemBody {
        self.http.fetch_content(&self.content_url(item_id), cap)
    }

    /// A link from the provider, or a committed one: it must keep the base URL's origin and pass the trust rule.
    /// The error names only the token's digest.
    fn check_link(&self, link: &str) -> Result<(), SourceError> {
        let same = origin(link).is_some_and(|o| o == self.origin)
            && link.len() > self.origin.len()
            && link.as_bytes()[self.origin.len()] == b'/';
        if !same || check_url("the link", link, self.http.trusted()).is_err() {
            return Err(SourceError::Contract(format!(
                "the link {} does not keep the base URL's scheme, host and port, so it is not followed",
                token_digest(link)
            )));
        }
        Ok(())
    }
}

impl TokenSource for GraphDeltaSource {
    fn key(&self) -> String {
        format!("graph:{}", escape_component(&self.cfg.name))
    }

    fn identity(&mut self) -> Result<String, SourceError> {
        Ok(self.cfg.drive_id.clone())
    }

    fn fetch_page(&mut self, token: Option<&str>) -> Result<TokenPage, TokenError> {
        let url = match token {
            None => self.start_url(),
            Some(t) => {
                self.check_link(t)?;
                t.to_string()
            }
        };
        let prefer: Vec<(&'static str, &str)> = self
            .cfg
            .prefer
            .as_deref()
            .map(|p| ("prefer", p))
            .into_iter()
            .collect();
        let body = match self.http.get_or_gone(&url, "the delta request", &prefer)? {
            Gone::Body(b) => b,
            Gone::Resync(reason) => return Err(TokenError::Resync(reason)),
        };
        let page = parse_page(&body)?;
        let next = match (page.next_link, page.delta_link) {
            (Some(n), None) => Continuation::More(n),
            (None, Some(d)) => Continuation::RoundEnd(d),
            (Some(_), Some(_)) => {
                return Err(SourceError::Contract(
                    "the delta page has both @odata.nextLink and @odata.deltaLink".into(),
                )
                .into())
            }
            (None, None) => {
                return Err(SourceError::Contract(
                    "the delta page has neither @odata.nextLink nor @odata.deltaLink".into(),
                )
                .into())
            }
        };
        self.check_link(next.token())?;
        let items = page
            .value
            .iter()
            .map(|raw| {
                classify_element(
                    &self.cfg.drive_id,
                    raw.get().as_bytes(),
                    self.cfg.max_item_bytes,
                )
            })
            .collect();
        Ok(TokenPage { items, next })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use melt_http::StaticToken;

    fn cfg(base: &str) -> GraphDeltaConfig {
        GraphDeltaConfig::new(
            "lib",
            base,
            "b!drive",
            Arc::new(StaticToken::new("t".to_string())),
        )
    }

    #[test]
    fn config_check_refuses_what_cannot_run_safely() {
        assert!(cfg("http://127.0.0.1:9/v1.0").check().is_ok());
        let refused = |c: GraphDeltaConfig, needle: &str| {
            let e = c.check().expect_err(needle);
            assert!(e.contains(needle), "{e:?} should name {needle:?}");
        };
        refused(cfg("https://graph.example.com/v1.0"), "trust_pem");
        refused(cfg("http://graph.example.com/v1.0"), "not loopback");
        refused(cfg("http://127.0.0.1:9/v1.0?x=1"), "query");
        refused(
            GraphDeltaConfig {
                drive_id: " ".into(),
                ..cfg("http://127.0.0.1:9/v1.0")
            },
            "drive_id",
        );
        refused(
            GraphDeltaConfig {
                page_size: Some(0),
                ..cfg("http://127.0.0.1:9/v1.0")
            },
            "page_size",
        );
    }

    #[test]
    fn config_prefer_defaults_to_sharing_and_refuses_a_bad_header_value() {
        assert_eq!(
            GRAPH_DELTA_PREFER,
            "deltashowsharingchanges, hierarchicalsharing"
        );
        let c = cfg("http://127.0.0.1:9/v1.0");
        assert_eq!(c.prefer.as_deref(), Some(GRAPH_DELTA_PREFER));
        assert!(c.check().is_ok());
        let with = |p: Option<&str>| GraphDeltaConfig {
            prefer: p.map(str::to_string),
            ..cfg("http://127.0.0.1:9/v1.0")
        };
        assert!(with(None).check().is_ok(), "None sends no Prefer");
        assert!(with(Some("deltashowsharingchanges")).check().is_ok());
        assert!(with(Some("a,\tb")).check().is_ok(), "a tab is legal");
        for bad in [
            "",
            "  ",
            "a\r\nX-Evil: 1",
            "a\nb",
            "a\rb",
            "a\0b",
            "a\x7fb",
            "caf\u{e9}",
        ] {
            let e = with(Some(bad)).check().expect_err(bad);
            assert!(e.contains("prefer"), "{e:?} should name prefer");
        }
    }

    #[test]
    fn config_check_takes_public_roots_alone_and_refuses_both_trust_options() {
        let public = GraphDeltaConfig {
            trust_public_roots: true,
            ..cfg("https://graph.microsoft.com/v1.0")
        };
        assert_eq!(public.check(), Ok(()));
        let s = GraphDeltaSource::new(public).expect("a public-roots source builds");
        assert!(s
            .check_link("https://graph.microsoft.com/v1.0/drives/x/root/delta?token=a")
            .is_ok());
        let both = GraphDeltaConfig {
            trust_pem: Some(b"pem".to_vec()),
            trust_public_roots: true,
            ..cfg("https://graph.microsoft.com/v1.0")
        };
        let e = both.check().unwrap_err();
        assert!(
            e.contains("trust_pem") && e.contains("trust_public_roots"),
            "{e}"
        );
    }

    #[test]
    fn links_must_keep_the_base_origin() {
        let s = GraphDeltaSource::new(cfg("http://127.0.0.1:9/v1.0")).unwrap();
        assert!(s
            .check_link("http://127.0.0.1:9/v1.0/drives/x/root/delta?token=a")
            .is_ok());
        for bad in [
            "http://127.0.0.1:10/v1.0/drives/x/root/delta?token=a",
            "http://evil.example/v1.0/drives/x/root/delta?token=a",
            "http://127.0.0.1:9@evil.example/x",
            "http://127.0.0.1:9",
            "https://127.0.0.1:9/v1.0/x",
            "not a url",
        ] {
            let e = s.check_link(bad).unwrap_err().to_string();
            assert!(!e.contains("token=a") && !e.contains("evil"), "{e}");
        }
    }

    #[test]
    fn the_start_url_encodes_the_drive_and_asks_for_the_page_size() {
        let mut c = cfg("http://127.0.0.1:9/v1.0/");
        c.drive_id = "b!a/b c".into();
        c.page_size = Some(50);
        let s = GraphDeltaSource::new(c).unwrap();
        assert_eq!(
            s.start_url(),
            "http://127.0.0.1:9/v1.0/drives/b!a%2Fb%20c/root/delta?$top=50"
        );
    }

    #[test]
    fn elements_are_keyed_on_drive_item_and_version() {
        let ok = |raw: &str| match classify_element("d:1", raw.as_bytes(), 1024) {
            Fetched::Ok(i) => i.id,
            other => panic!("{other:?}"),
        };
        assert_eq!(ok(r#"{"id":"A","cTag":"c1","eTag":"e1"}"#), "d%3A1:A:c1");
        assert_eq!(ok(r#"{"id":"A","eTag":"e1"}"#), "d%3A1:A:e1");
        assert_eq!(
            ok(r#"{"id":"A","deleted":{"state":"deleted"}}"#),
            "d%3A1:A:deleted"
        );
        assert_ne!(
            ok(r#"{"id":"A","cTag":"c1"}"#),
            ok(r#"{"id":"A","cTag":"c2"}"#)
        );
        let bad = |raw: &str| match classify_element("d", raw.as_bytes(), 64) {
            Fetched::Bad { id, reason, .. } => (id, reason),
            other => panic!("{other:?}"),
        };
        assert!(bad(r#"{"id":"A"}"#).1.contains("cTag"));
        assert_eq!(bad(r#"{"id":"A"}"#).0, "d:A:unversioned");
        assert!(bad(r#"{"cTag":"c"}"#).1.contains("id"));
        assert_eq!(
            bad("[1]"),
            bad("[1]"),
            "a replayed bad element keeps its id"
        );
        assert!(bad(&format!(r#"{{"id":"A","cTag":"{}"}}"#, "x".repeat(80)))
            .1
            .contains("max_item_bytes"));
    }

    #[test]
    fn overlap_is_refused() {
        let s = GraphDeltaSource::new(cfg("http://127.0.0.1:9/v1.0")).unwrap();
        let mut c = Config::new("k");
        assert!(s.check_runner_config(&c).is_ok());
        c.overlap = 1;
        assert!(s.check_runner_config(&c).unwrap_err().contains("overlap"));
    }

    #[test]
    fn reconciliation_level_three_is_refused() {
        let mut s = GraphDeltaSource::new(cfg("http://127.0.0.1:9/v1.0")).unwrap();
        let e = s.enumerate_round().unwrap_err().to_string();
        assert!(e.contains("refused") && e.contains("level"), "{e}");
    }
}
