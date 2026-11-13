//! The token provider seam: where an outbound caller gets the bearer token it sends.
//!
//! A caller that holds one fixed token wraps it in [`StaticToken`], which is what `ClientBuilder::bearer` and
//! `Client::with_bearer` always did. A caller whose token expires, such as an OAuth 2.0 client-credentials grant
//! (`oauth::ClientCredentials`, behind the `oauth` feature), uses [`RefreshingToken`]: it caches the token until its
//! lifetime minus a skew, fetches at most once at a time, and drops the token on [`TokenProvider::invalidate`] so the
//! next call fetches a fresh one. A caller that got a 401 calls `invalidate` and retries that request once.
//!
//! No type here prints a token. [`AccessToken`] has no `Display`, and its `Debug` shows only its length.
//! See `docs/design/http.md`, "Token providers".

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::Instant;

/// A bearer access token. No `Display`. `Debug` shows the length only. Read it with [`AccessToken::expose`] only to
/// put it in an `Authorization` header.
#[derive(Clone, PartialEq, Eq)]
pub struct AccessToken(Arc<str>);

impl AccessToken {
    pub fn new(token: impl Into<String>) -> AccessToken {
        AccessToken(Arc::from(token.into()))
    }

    /// The token text. Never log or format the result.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AccessToken(<redacted, {} bytes>)", self.0.len())
    }
}

/// Why no token could be had. No variant carries a credential, a signed assertion, or a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenError {
    /// The provider's settings cannot be used, such as a token URL the trust rule refuses. No request was sent.
    Config(String),
    /// The credential could not be read or used: the lease was refused, or the leased key does not load.
    Credential(String),
    /// The token endpoint refused the grant (HTTP 400 or 401). Never retried. `code` is the OAuth `error` code, and
    /// the ids are the endpoint's correlation and trace ids, each cut to a short safe alphabet. The endpoint's
    /// `error_description` is never kept.
    Refused {
        status: u16,
        code: String,
        correlation_id: Option<String>,
        trace_id: Option<String>,
    },
    /// The endpoint could not be reached or kept failing past the retry bound, or answered something unusable.
    Unavailable(String),
}

impl fmt::Display for TokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TokenError::Config(m) => write!(f, "token provider config: {m}"),
            TokenError::Credential(m) => write!(f, "token credential: {m}"),
            TokenError::Refused {
                status,
                code,
                correlation_id,
                trace_id,
            } => {
                write!(
                    f,
                    "the token endpoint refused the grant: HTTP {status}, {code}"
                )?;
                if let Some(c) = correlation_id {
                    write!(f, ", correlation id {c}")?;
                }
                if let Some(t) = trace_id {
                    write!(f, ", trace id {t}")?;
                }
                Ok(())
            }
            TokenError::Unavailable(m) => write!(f, "token endpoint unavailable: {m}"),
        }
    }
}

impl std::error::Error for TokenError {}

/// The future [`TokenProvider::token`] returns.
pub type TokenFuture<'a> =
    Pin<Box<dyn Future<Output = Result<AccessToken, TokenError>> + Send + 'a>>;

/// Where an outbound caller gets its bearer token.
pub trait TokenProvider: Send + Sync + fmt::Debug {
    /// The token to send now: a cached one while it is fresh, else a fresh one.
    fn token(&self) -> TokenFuture<'_>;

    /// Drop the cached token, so the next [`token`](TokenProvider::token) call fetches a fresh one. A caller calls it
    /// after a 401.
    fn invalidate(&self);

    /// Whether [`invalidate`](TokenProvider::invalidate) can lead to another token. A fixed token cannot, so a caller
    /// does not retry a 401 under it. The default is true.
    fn refreshes(&self) -> bool {
        true
    }
}

/// One fixed token, as `ClientBuilder::bearer` sends. `invalidate` does nothing, and `refreshes` is false.
#[derive(Clone)]
pub struct StaticToken(AccessToken);

impl StaticToken {
    pub fn new(token: impl Into<String>) -> StaticToken {
        StaticToken(AccessToken::new(token))
    }
}

impl fmt::Debug for StaticToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("StaticToken").field(&self.0).finish()
    }
}

impl TokenProvider for StaticToken {
    fn token(&self) -> TokenFuture<'_> {
        let t = self.0.clone();
        Box::pin(async move { Ok(t) })
    }

    fn invalidate(&self) {}

    fn refreshes(&self) -> bool {
        false
    }
}

/// What one fetch returns: the token and how long the issuer says it lives (`expires_in`).
pub struct Fetched {
    pub token: AccessToken,
    pub expires_in: Duration,
}

impl fmt::Debug for Fetched {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Fetched")
            .field("token", &self.token)
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

/// The future one fetch returns.
pub type FetchFuture = Pin<Box<dyn Future<Output = Result<Fetched, TokenError>> + Send>>;
/// One fetch of a fresh token.
pub type Fetch = Arc<dyn Fn() -> FetchFuture + Send + Sync>;
type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// The default skew: a token is refreshed this long before the issuer says it expires.
pub const DEFAULT_SKEW: Duration = Duration::from_secs(5 * 60);
/// The smallest skew a provider accepts. A smaller one is raised to this.
pub const MIN_SKEW: Duration = Duration::from_secs(30);

/// A token fetched on demand and cached until `expires_in` minus the skew. The next `token()` call after that
/// fetches again. At most one fetch runs at a time per provider: a caller that arrives during a fetch waits for it
/// and takes its token. [`TokenProvider::invalidate`] drops the cached token.
pub struct RefreshingToken {
    label: String,
    fetch: Fetch,
    skew: Duration,
    clock: Clock,
    cached: Mutex<Option<(AccessToken, Instant)>>,
    gate: tokio::sync::Mutex<()>,
}

impl fmt::Debug for RefreshingToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let held = self.cached.lock().map(|c| c.is_some()).unwrap_or(false);
        f.debug_struct("RefreshingToken")
            .field("label", &self.label)
            .field("skew", &self.skew)
            .field("cached", &held)
            .finish_non_exhaustive()
    }
}

impl RefreshingToken {
    /// A provider that calls `fetch` for each fresh token. `label` names it in `Debug` and must not be a secret.
    pub fn new(label: impl Into<String>, fetch: Fetch) -> RefreshingToken {
        RefreshingToken {
            label: label.into(),
            fetch,
            skew: DEFAULT_SKEW,
            clock: Arc::new(Instant::now),
            cached: Mutex::new(None),
            gate: tokio::sync::Mutex::new(()),
        }
    }

    /// Refresh this long before the token expires. Never below [`MIN_SKEW`]: a smaller value is raised to it.
    pub fn with_skew(mut self, skew: Duration) -> RefreshingToken {
        self.skew = skew.max(MIN_SKEW);
        self
    }

    /// Read the time from `clock` instead of the tokio clock, for a test.
    pub fn with_clock(
        mut self,
        clock: impl Fn() -> Instant + Send + Sync + 'static,
    ) -> RefreshingToken {
        self.clock = Arc::new(clock);
        self
    }

    /// The skew in force.
    pub fn skew(&self) -> Duration {
        self.skew
    }

    fn fresh(&self) -> Option<AccessToken> {
        let now = (self.clock)();
        let cached = self.cached.lock().unwrap_or_else(|p| p.into_inner());
        match &*cached {
            Some((t, refresh_at)) if now < *refresh_at => Some(t.clone()),
            _ => None,
        }
    }

    async fn get(&self) -> Result<AccessToken, TokenError> {
        if let Some(t) = self.fresh() {
            return Ok(t);
        }
        let _one_fetch = self.gate.lock().await;
        // Another caller may have fetched while this one waited.
        if let Some(t) = self.fresh() {
            return Ok(t);
        }
        let got = (self.fetch)().await?;
        let refresh_at = (self.clock)() + got.expires_in.saturating_sub(self.skew);
        *self.cached.lock().unwrap_or_else(|p| p.into_inner()) =
            Some((got.token.clone(), refresh_at));
        Ok(got.token)
    }
}

impl TokenProvider for RefreshingToken {
    fn token(&self) -> TokenFuture<'_> {
        Box::pin(self.get())
    }

    fn invalidate(&self) {
        *self.cached.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn counting(expires_in: Duration, delay: Duration) -> (Fetch, Arc<AtomicUsize>) {
        let n = Arc::new(AtomicUsize::new(0));
        let seen = n.clone();
        let fetch: Fetch = Arc::new(move || {
            let n = seen.clone();
            Box::pin(async move {
                let i = n.fetch_add(1, Ordering::SeqCst) + 1;
                tokio::time::sleep(delay).await;
                Ok(Fetched {
                    token: AccessToken::new(format!("tok-{i}")),
                    expires_in,
                })
            })
        });
        (fetch, n)
    }

    struct TestClock(Mutex<Instant>);

    impl TestClock {
        fn advance(&self, d: Duration) {
            *self.0.lock().unwrap() += d;
        }
        fn now(&self) -> Instant {
            *self.0.lock().unwrap()
        }
    }

    #[tokio::test]
    async fn the_cache_holds_until_expiry_minus_skew_then_fetches_again() {
        let clock = Arc::new(TestClock(Mutex::new(Instant::now())));
        let c = clock.clone();
        let (fetch, n) = counting(Duration::from_secs(3600), Duration::ZERO);
        let p = RefreshingToken::new("test", fetch).with_clock(move || c.now());
        assert_eq!(p.skew(), DEFAULT_SKEW);
        assert_eq!(p.token().await.unwrap().expose(), "tok-1");
        clock.advance(Duration::from_secs(3600 - 300 - 1));
        assert_eq!(
            p.token().await.unwrap().expose(),
            "tok-1",
            "fresh until expiry minus skew"
        );
        assert_eq!(n.load(Ordering::SeqCst), 1);
        clock.advance(Duration::from_secs(1));
        assert_eq!(
            p.token().await.unwrap().expose(),
            "tok-2",
            "refreshed at expiry minus skew"
        );
        assert_eq!(n.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn the_skew_is_never_below_thirty_seconds() {
        let (fetch, _) = counting(Duration::from_secs(3600), Duration::ZERO);
        let p = RefreshingToken::new("test", fetch).with_skew(Duration::from_secs(1));
        assert_eq!(p.skew(), MIN_SKEW);
        let (fetch, _) = counting(Duration::from_secs(3600), Duration::ZERO);
        let p = RefreshingToken::new("test", fetch).with_skew(Duration::from_secs(600));
        assert_eq!(p.skew(), Duration::from_secs(600));
    }

    #[tokio::test]
    async fn invalidate_forces_a_fetch() {
        let (fetch, n) = counting(Duration::from_secs(3600), Duration::ZERO);
        let p = RefreshingToken::new("test", fetch);
        assert_eq!(p.token().await.unwrap().expose(), "tok-1");
        assert_eq!(p.token().await.unwrap().expose(), "tok-1");
        p.invalidate();
        assert_eq!(p.token().await.unwrap().expose(), "tok-2");
        assert_eq!(n.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn two_threads_at_expiry_cause_one_fetch() {
        let (fetch, n) = counting(Duration::from_secs(3600), Duration::from_millis(200));
        let p = Arc::new(RefreshingToken::new("test", fetch));
        let threads: Vec<_> = (0..2)
            .map(|_| {
                let p = p.clone();
                std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_time()
                        .build()
                        .unwrap();
                    rt.block_on(p.token()).unwrap()
                })
            })
            .collect();
        let got: Vec<AccessToken> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(n.load(Ordering::SeqCst), 1, "one fetch for both callers");
        assert_eq!(got[0], got[1]);
    }

    #[tokio::test]
    async fn a_static_token_never_refreshes_and_never_prints() {
        let p = StaticToken::new("tok-STATIC-CANARY-81c");
        assert!(!p.refreshes());
        p.invalidate();
        assert_eq!(p.token().await.unwrap().expose(), "tok-STATIC-CANARY-81c");
        let shown = format!("{p:?} {:?}", p.token().await.unwrap());
        assert!(!shown.contains("CANARY"), "{shown}");
    }
}
