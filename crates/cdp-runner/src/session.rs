//! A live Chromium session: launch, screenshots, the accessibility tree, and
//! JavaScript evaluation. The role-and-name steps are in [`crate::steps`].

use crate::launch::{start_chrome_with_retry, LaunchOptions};
use crate::static_server::StaticServer;
use crate::transport::{CdpClient, WebSocket};
use std::path::PathBuf;
use std::process::Child;
use std::time::Duration;

/// A live browser session. Created with [`BrowserSession::open`] for any URL,
/// with a static server attached by [`BrowserSession::attach_server`]. Dropping it kills Chromium
/// and removes its profile.
pub struct BrowserSession {
    pub(crate) ws: WebSocket,
    /// Where `take_screenshot` writes PNGs. `None` makes it a no-op.
    pub screenshot_dir: Option<PathBuf>,
    chrome: Option<Child>,
    server: Option<StaticServer>,
    profile_dir: Option<PathBuf>,
    /// The URL the browser was opened at.
    pub url: String,
}

impl BrowserSession {
    /// Start Chromium at `url`, connect the CDP WebSocket, and enable the Page,
    /// Runtime, DOM, and Input domains. Returns `Err(NO_BROWSER)` when no
    /// browser is installed.
    pub fn open(url: &str, options: &LaunchOptions) -> Result<Self, String> {
        let launched = start_chrome_with_retry(options, url)?;
        let mut ws = WebSocket::connect(&launched.ws_url)?;
        {
            let mut cdp = CdpClient::new(&mut ws);
            cdp.send("Page.enable", "{}")?;
            cdp.send("Runtime.enable", "{}")?;
            cdp.send("DOM.enable", "{}")?;
            cdp.send("Input.enable", "{}")?;
        }
        Ok(Self {
            ws,
            screenshot_dir: None,
            chrome: Some(launched.child),
            server: None,
            profile_dir: Some(launched.profile_dir),
            url: url.to_string(),
        })
    }

    /// Keep `server` alive as long as this session: it is dropped with the browser.
    pub fn attach_server(&mut self, server: StaticServer) {
        self.server = Some(server);
    }

    /// A command channel for raw CDP calls that the role-and-name steps do not cover.
    pub fn cdp(&mut self) -> CdpClient<'_> {
        CdpClient::new(&mut self.ws)
    }

    /// How long each CDP command waits for its reply. The default is
    /// [`crate::DEFAULT_CALL_TIMEOUT`]. A timeout error names the method, the time
    /// waited, and this limit.
    pub fn call_timeout(&self) -> Duration {
        self.ws.call_timeout
    }

    /// Set how long each later CDP command waits for its reply. A reply that
    /// arrives sooner returns at once, so a large limit costs nothing when the
    /// browser is healthy.
    pub fn set_call_timeout(&mut self, timeout: Duration) {
        self.ws.call_timeout = timeout;
    }

    /// Evaluate a JavaScript expression in the page and return its string value.
    /// Used to read DOM attributes that Chromium's accessibility tree has no
    /// property for, such as `aria-sort`.
    pub fn eval(&mut self, expr: &str) -> Result<String, String> {
        CdpClient::new(&mut self.ws).eval_str(expr)
    }

    /// Like [`BrowserSession::eval`] with a caller-chosen timeout. Used by
    /// tests that drive WebGL directly.
    pub fn eval_string(
        &mut self,
        expr: &str,
        timeout: std::time::Duration,
    ) -> Result<String, String> {
        CdpClient::new(&mut self.ws).eval_str_timeout(expr, timeout)
    }
}

impl Drop for BrowserSession {
    fn drop(&mut self) {
        if let Some(ref mut child) = self.chrome {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.server.take();
        if let Some(ref dir) = self.profile_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
