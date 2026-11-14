//! A Chromium test driver over the Chrome DevTools Protocol.
//!
//! Open any URL with [`BrowserSession::open`], then select elements by
//! accessibility role and name: [`BrowserSession::query`],
//! [`BrowserSession::click_element`], [`BrowserSession::type_into`],
//! [`BrowserSession::upload_files`], and [`BrowserSession::screenshot_png`].
//! A missing element fails with a [`StepError`] that names the role, the name,
//! and what the page has instead.
//!
//! The protocol plumbing is bought, never hand-written. `tungstenite` speaks
//! WebSocket, `ureq` speaks HTTP to Chromium's /json endpoints, `tiny_http`
//! serves a test's static files, and `base64` decodes screenshots. This crate
//! only writes CDP JSON messages. The browser is pinned in [`pin`]. Nothing here knows an app: the Wham
//! demo flows live in `wham/crates/wham-cdp`, built on [`BrowserSession::cdp`].

mod launch;
pub mod pin;
pub mod pixel_diff;
mod session;
mod static_server;
mod steps;
mod transport;

#[cfg(test)]
mod transport_tests;

pub use launch::{find_chrome_bin, LaunchOptions, NO_BROWSER};
pub use session::BrowserSession;
pub use static_server::StaticServer;
pub use steps::{Element, StepError, DEFAULT_WAIT};
pub use transport::{CdpClient, DEFAULT_CALL_TIMEOUT};
