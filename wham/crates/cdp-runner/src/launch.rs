//! Finding and starting Chromium, and connecting to its CDP endpoint.
//!
//! The browser is found in this order: `CDP_CHROME_BIN`, the pinned Chrome for
//! Testing build under the cdp-runner cache ([`crate::pin`]), the newest
//! Playwright build under `~/.cache/ms-playwright`, then `PATH`.

use crate::pin;
use crate::transport::{extract_ws_from_target, http_get_text};
use serde_json::Value;
use std::env;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How Chromium is started.
#[derive(Clone, Debug)]
pub struct LaunchOptions {
    /// Remote debugging port. `0` picks a free port.
    pub port: u16,
    /// Run without a window.
    pub headless: bool,
    /// Window size in CSS pixels.
    pub window: (u32, u32),
    /// The browser binary. `None` runs the search described in the module docs.
    pub chrome_bin: Option<PathBuf>,
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            port: env::var("CDP_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            headless: env::var("CDP_HEADLESS").unwrap_or_else(|_| "1".to_string()) != "0",
            window: (1280, 720),
            chrome_bin: None,
        }
    }
}

/// A Chromium process started by this crate, with its profile directory and CDP URL.
pub(crate) struct LaunchedChrome {
    pub(crate) child: Child,
    pub(crate) profile_dir: PathBuf,
    pub(crate) ws_url: String,
}

/// The error `BrowserSession::launch` returns when no browser is installed.
pub const NO_BROWSER: &str = "chrome binary not found";

/// Bind to port 0 and let the OS assign a free port, then return it.
pub(crate) fn find_free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("find_free_port: bind failed")
        .local_addr()
        .expect("find_free_port: local_addr failed")
        .port()
}

/// Start Chromium at `target_url` and return the CDP WebSocket URL of that page.
/// In headless mode `--headless=new` is tried first, then the old `--headless`.
pub(crate) fn start_chrome_with_retry(
    options: &LaunchOptions,
    target_url: &str,
) -> Result<LaunchedChrome, String> {
    let port = if options.port == 0 {
        find_free_port()
    } else {
        options.port
    };
    let bin = match &options.chrome_bin {
        Some(bin) => bin.clone(),
        None => find_chrome_bin().ok_or_else(|| NO_BROWSER.to_string())?,
    };
    if !options.headless {
        let (child, dir) = start_chrome(&bin, port, options.window, None, target_url)?;
        let ws_url = wait_for_ws_url(port, target_url, Duration::from_secs(10))?;
        return Ok(LaunchedChrome {
            child,
            profile_dir: dir,
            ws_url,
        });
    }

    let mut last_err = None;
    for headless_arg in ["--headless=new", "--headless"] {
        let (mut child, dir) =
            start_chrome(&bin, port, options.window, Some(headless_arg), target_url)?;
        match wait_for_ws_url(port, target_url, Duration::from_secs(10)) {
            Ok(ws_url) => {
                return Ok(LaunchedChrome {
                    child,
                    profile_dir: dir,
                    ws_url,
                })
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_dir_all(&dir);
                last_err = Some(err);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| "chrome start failed".to_string()))
}

fn start_chrome(
    bin: &Path,
    port: u16,
    window: (u32, u32),
    headless_arg: Option<&str>,
    target_url: &str,
) -> Result<(Child, PathBuf), String> {
    let profile_dir = new_profile_dir()?;
    let mut cmd = Command::new(bin);
    cmd.arg(format!("--remote-debugging-port={}", port))
        .arg(format!("--window-size={},{}", window.0, window.1))
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        // The pages are this crate's own servers on loopback. Containers
        // without unprivileged user namespaces cannot start Chromium's sandbox.
        .arg("--no-sandbox")
        .arg("--disable-dev-shm-usage");
    if let Some(arg) = headless_arg {
        cmd.arg(arg);
    }
    // Extra flags, space separated, from `CDP_CHROME_ARGS`.
    if let Ok(extra) = env::var("CDP_CHROME_ARGS") {
        for arg in extra.split_whitespace() {
            cmd.arg(arg);
        }
    }
    cmd.arg(target_url);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = cmd
        .spawn()
        .map_err(|e| format!("chrome start failed ({}): {}", bin.display(), e))?;
    Ok((child, profile_dir))
}

fn new_profile_dir() -> Result<PathBuf, String> {
    let mut dir = env::temp_dir();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("time error: {}", e))?
        .as_millis();
    let pid = std::process::id();
    dir.push(format!("cdp-runner-profile-{}-{}", pid, now));
    std::fs::create_dir_all(&dir).map_err(|e| format!("profile dir: {}", e))?;
    Ok(dir)
}

/// The browser this crate would start, or `None` when there is none.
pub fn find_chrome_bin() -> Option<PathBuf> {
    if let Ok(bin) = env::var("CDP_CHROME_BIN") {
        return Some(PathBuf::from(bin));
    }
    if let Some(bin) = pin::installed_chrome() {
        return Some(bin);
    }
    if let Some(bin) = newest_playwright_chromium() {
        return Some(bin);
    }
    let candidates = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "google-chrome",
        "chromium",
        "chromium-browser",
        "chrome",
    ];
    candidates.iter().find_map(|c| which(c).map(PathBuf::from))
}

/// The newest `chromium-<rev>` build Playwright installed under `~/.cache/ms-playwright`.
fn newest_playwright_chromium() -> Option<PathBuf> {
    let home = env::var("HOME").ok()?;
    let root = Path::new(&home).join(".cache/ms-playwright");
    let mut found: Vec<(u64, PathBuf)> = Vec::new();
    for dir in std::fs::read_dir(&root).ok()?.flatten() {
        let name = dir.file_name().to_string_lossy().into_owned();
        let Some(rev) = name
            .strip_prefix("chromium-")
            .and_then(|r| r.parse::<u64>().ok())
        else {
            continue;
        };
        for sub in ["chrome-linux64/chrome", "chrome-linux/chrome"] {
            let bin = dir.path().join(sub);
            if bin.is_file() {
                found.push((rev, bin));
            }
        }
    }
    found.sort();
    found.pop().map(|(_, bin)| bin)
}

fn which(bin: &str) -> Option<String> {
    if bin.contains('/') {
        if Path::new(bin).exists() {
            return Some(bin.to_string());
        }
        return None;
    }
    let path = env::var("PATH").ok()?;
    for entry in path.split(':') {
        let candidate = format!("{}/{}", entry, bin);
        if Path::new(&candidate).exists() {
            return Some(candidate);
        }
    }
    None
}

/// Read Chromium's /json/list and pick the page target showing `target_url`,
/// else the first page, else any target.
pub(crate) fn fetch_ws_url(port: u16, target_url: &str) -> Result<String, String> {
    let list_body = http_get_text(&format!("http://127.0.0.1:{}/json/list", port))?;
    let list_json: Value =
        serde_json::from_str(&list_body).map_err(|e| format!("ws list parse error: {}", e))?;
    let list = list_json
        .as_array()
        .ok_or_else(|| "ws list not array".to_string())?;

    let mut fallback_page: Option<String> = None;
    let mut fallback_any: Option<String> = None;

    for entry in list {
        if let Some(ws) = extract_ws_from_target(entry) {
            let url = entry.get("url").and_then(|v| v.as_str()).unwrap_or("");
            let entry_type = entry.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if url == target_url || url == target_url.trim_end_matches("index.html") {
                return Ok(ws);
            }
            if entry_type == "page" && fallback_page.is_none() {
                fallback_page = Some(ws.clone());
            }
            if fallback_any.is_none() {
                fallback_any = Some(ws);
            }
        }
    }

    if let Some(ws) = fallback_page.or(fallback_any) {
        return Ok(ws);
    }

    let mut preview_list = list_body.replace('\n', " ");
    if preview_list.len() > 200 {
        preview_list.truncate(200);
    }
    Err(format!("ws url not found (list: {})", preview_list))
}

fn wait_for_ws_url(port: u16, target_url: &str, timeout: Duration) -> Result<String, String> {
    let start = Instant::now();
    loop {
        match fetch_ws_url(port, target_url) {
            Ok(url) => return Ok(url),
            Err(err) => {
                if start.elapsed() >= timeout {
                    return Err(err);
                }
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
}
