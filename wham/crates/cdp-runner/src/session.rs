//! A live Chromium session: launch, screenshots, the accessibility tree, and
//! JavaScript evaluation. The role-and-name steps are in [`crate::steps`].

use crate::launch::{start_chrome_with_retry, LaunchOptions};
use crate::static_server::StaticServer;
use crate::transport::{CdpClient, WebSocket};
use std::path::PathBuf;
use std::process::Child;

/// A live browser session. Created with [`BrowserSession::open`] for any URL,
/// or [`BrowserSession::launch`] for the Wham demo. Dropping it kills Chromium
/// and removes its profile.
pub struct BrowserSession {
    pub(crate) ws: WebSocket,
    /// Where `take_screenshot` writes PNGs. `None` makes it a no-op.
    pub screenshot_dir: Option<PathBuf>,
    chrome: Option<Child>,
    pub(crate) server: Option<StaticServer>,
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
