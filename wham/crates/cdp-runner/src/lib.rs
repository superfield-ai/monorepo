//! A small Chromium driver over the Chrome DevTools Protocol.
//!
//! The protocol plumbing is bought, never hand-written. `tungstenite` speaks
//! WebSocket, `ureq` speaks HTTP to Chromium's /json endpoints, and `base64`
//! decodes screenshots. This file only writes CDP JSON messages.

use base64::Engine as _;
use serde_json::Value;
use std::env;
use std::io::ErrorKind;
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub mod pixel_diff;

#[cfg(test)]
mod transport_tests;

pub struct Config {
    pub url: String,
    pub port: u16,
    pub headless: bool,
    pub start_server: bool,
    pub start_chrome: bool,
    /// Optional directory to write PNG screenshots into.
    /// Populated from the `CDP_SCREENSHOT_DIR` env var.
    pub screenshot_dir: Option<std::path::PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            url: env::var("CDP_URL")
                .unwrap_or_else(|_| "http://127.0.0.1:8000/index.html".to_string()),
            port: env::var("CDP_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0), // 0 = auto-pick a free port at launch time
            headless: env::var("CDP_HEADLESS").unwrap_or_else(|_| "1".to_string()) != "0",
            start_server: env::var("CDP_NO_SERVER").unwrap_or_else(|_| "0".to_string()) != "1",
            start_chrome: env::var("CDP_NO_CHROME").unwrap_or_else(|_| "0".to_string()) != "1",
            screenshot_dir: env::var("CDP_SCREENSHOT_DIR")
                .ok()
                .map(std::path::PathBuf::from),
        }
    }
}

/// One node of Chromium's accessibility tree, as `Accessibility.getFullAXTree` reports it.
#[derive(Clone, Debug)]
pub struct AxNode {
    /// CDP node id.
    pub node_id: String,
    /// CDP id of the parent node, if any.
    pub parent_id: Option<String>,
    /// Chromium's computed role, such as `columnheader` or `generic`.
    pub role: String,
    /// Chromium's computed accessible name.
    pub name: String,
    /// Whether Chromium left the node out of the tree exposed to assistive technology.
    pub ignored: bool,
    /// Role-specific properties (`selected`, `level`, ...) as name and value strings.
    pub properties: Vec<(String, String)>,
}

impl AxNode {
    /// The value of the property `name`, if Chromium reported it.
    pub fn property(&self, name: &str) -> Option<&str> {
        self.properties
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// A live browser session. Created with `BrowserSession::launch`, dropped to
/// clean up Chrome and the file server.
pub struct BrowserSession {
    ws: WebSocket,
    pub screenshot_dir: Option<std::path::PathBuf>,
    chrome: Option<Child>,
    server: Option<Child>,
    profile_dir: Option<std::path::PathBuf>,
    pub url: String,
}

impl BrowserSession {
    /// Launch Chrome (and optionally a local HTTP server), connect the CDP
    /// WebSocket, and enable the necessary domains.  Returns `Err` if Chrome
    /// is not installed — callers should translate that into a graceful skip.
    pub fn launch(config: &Config) -> Result<Self, String> {
        // Resolve the HTTP server port: if the config URL contains port 0 or
        // if we need to start a fresh server, pick a free port so parallel
        // test sessions don't collide on 8000.
        let (app_url, server) = if config.start_server {
            let server_port = find_free_port();
            let child = start_server(server_port)?;
            thread::sleep(Duration::from_millis(300));
            // Rewrite the base URL to use the dynamically allocated server port.
            let url = replace_port_in_url(&config.url, server_port);
            (url, Some(child))
        } else {
            (config.url.clone(), None)
        };

        // Resolve the CDP (Chrome remote debugging) port.
        let cdp_port = if config.port == 0 {
            find_free_port()
        } else {
            config.port
        };

        let (chrome, profile_dir, ws_url) = if config.start_chrome {
            let (child, dir, ws_url) =
                start_chrome_with_retry(cdp_port, config.headless, &app_url)?;
            (Some(child), Some(dir), ws_url)
        } else {
            return Err("CDP_NO_CHROME is set; chromium must be started explicitly".to_string());
        };

        let mut ws = WebSocket::connect(&ws_url)?;
        {
            let mut cdp = CdpClient::new(&mut ws);
            cdp.send("Page.enable", "{}")?;
            cdp.send("Runtime.enable", "{}")?;
            cdp.send("Input.enable", "{}")?;
        }

        Ok(Self {
            ws,
            screenshot_dir: config.screenshot_dir.clone(),
            chrome,
            server,
            profile_dir,
            url: app_url,
        })
    }

    /// Navigate to `?scenario=<name>` and wait for the app to be ready.
    /// Drives to a specific demo scenario (sign-in, checkout, notifications).
    pub fn navigate_to_scenario(&mut self, scenario: &str) {
        let base = self.url.split('?').next().unwrap_or(&self.url).to_string();
        let url = format!("{}?scenario={}", base, scenario);
        let mut cdp = CdpClient::new(&mut self.ws);
        let _ = cdp.send(
            "Page.navigate",
            &format!("{{\"url\":\"{}\"}}", url.replace('"', "\\\"")),
        );
        let _ = wait_for_eval_contains(
            &mut cdp,
            "document.readyState",
            "complete",
            Duration::from_secs(5),
        );
        let _ = wait_for_eval_contains(
            &mut cdp,
            "window.__app ? \"ready\" : \"\"",
            "ready",
            Duration::from_secs(5),
        );
        // Tick the app to apply the scenario and flush one rendered frame.
        for _ in 0..3 {
            let _ = cdp.eval_void(
                "window.__app && (window.__a11y = window.__app.frame(performance.now()))",
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }

    /// Navigate to the configured URL and wait for the app to be ready.
    /// After this call the app home screen is visible.
    pub fn navigate_to_app(&mut self) -> Result<(), String> {
        let url = self.url.clone();
        let mut cdp = CdpClient::new(&mut self.ws);
        cdp.send(
            "Page.navigate",
            &format!("{{\"url\":\"{}\"}}", url.replace('"', "\\\"")),
        )?;
        wait_for_eval_contains(
            &mut cdp,
            "document.readyState",
            "complete",
            Duration::from_secs(3),
        )?;
        wait_for_eval_contains(
            &mut cdp,
            "window.__app ? \"ready\" : \"\"",
            "ready",
            Duration::from_secs(3),
        )?;
        wait_for_a11y(&mut cdp, "GPU Forms UI", Duration::from_secs(3))?;
        Ok(())
    }

    /// Click the Dynamic Validation link and wait for the form to appear.
    /// Assumes `navigate_to_app` has already been called.
    pub fn open_dynamic_form(&mut self) -> Result<(), String> {
        let mut cdp = CdpClient::new(&mut self.ws);
        click_named(&mut cdp, "Dynamic Validation")?;
        thread::sleep(Duration::from_millis(200));
        wait_for_a11y(&mut cdp, "Username", Duration::from_secs(3))?;
        Ok(())
    }

    /// Click the last widget whose accessible name is exactly `name`, then render two
    /// frames: one to handle the click, one to draw its result.
    pub fn click(&mut self, name: &str) -> Result<(), String> {
        let mut cdp = CdpClient::new(&mut self.ws);
        let needle = name.replace('\\', "\\\\").replace('"', "\\\"");
        let json = cdp.eval_str(&format!(
            "(function(){{let b=null;const w=(n)=>{{if(!n)return; if(n.name===\"{needle}\")b=n.bounds; (n.children||[]).forEach(w);}}; w(window.__a11y && window.__a11y.root); return b ? JSON.stringify(b) : \"\";}})()"
        ))?;
        if json.is_empty() {
            return Err(format!("a11y node not found: {name}"));
        }
        let bounds: Bounds =
            serde_json::from_str(&json).map_err(|e| format!("bounds parse error: {e}"))?;
        tap_app(
            &mut cdp,
            bounds.x + bounds.w * 0.5,
            bounds.y + bounds.h * 0.5,
        )?;
        tick_app(&mut cdp)?;
        tick_app(&mut cdp)
    }

    /// Type valid values into the Username and Age fields.
    /// Assumes the dynamic form is already open.
    pub fn fill_form_valid_input(&mut self) -> Result<(), String> {
        let mut cdp = CdpClient::new(&mut self.ws);
        click_named(&mut cdp, "Username")?;
        cdp.eval_void("window.__app.handle_text_input('user1')")?;
        tick_app(&mut cdp)?;
        click_named(&mut cdp, "Age")?;
        cdp.eval_void("window.__app.handle_text_input('18')")?;
        tick_app(&mut cdp)?;
        Ok(())
    }

    /// Click Submit and wait for the submitting indicator.
    /// Assumes the form has been filled with valid input.
    pub fn click_submit_and_wait_for_submitting(&mut self) -> Result<(), String> {
        let mut cdp = CdpClient::new(&mut self.ws);
        click_named(&mut cdp, "Submit Profile")?;
        wait_for_a11y(&mut cdp, "Submitting...", Duration::from_secs(2))?;
        Ok(())
    }

    /// Wait for the success confirmation after a submit completes.
    /// Assumes the submitting state is already showing.
    pub fn wait_for_success(&mut self) -> Result<(), String> {
        let mut cdp = CdpClient::new(&mut self.ws);
        thread::sleep(Duration::from_millis(1100));
        wait_for_a11y(&mut cdp, "Saved successfully.", Duration::from_secs(3))?;
        Ok(())
    }

    /// Click Submit a second time and wait for the server-error rollback message.
    /// Assumes the success state is currently showing.
    pub fn click_submit_again_and_wait_for_rollback(&mut self) -> Result<(), String> {
        let mut cdp = CdpClient::new(&mut self.ws);
        click_named(&mut cdp, "Submit Profile")?;
        thread::sleep(Duration::from_millis(1100));
        wait_for_a11y(
            &mut cdp,
            "Server error, rolled back.",
            Duration::from_secs(3),
        )?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Composite helpers used by individual tests to reach a known start state
    // -----------------------------------------------------------------------

    /// Fresh load → app home screen.
    pub fn setup_initial_load(&mut self) -> Result<(), String> {
        self.navigate_to_app()
    }

    /// Fresh load → dynamic validation form open.
    pub fn setup_dynamic_form(&mut self) -> Result<(), String> {
        self.navigate_to_app()?;
        self.open_dynamic_form()
    }

    /// Fresh load → form filled with valid input.
    pub fn setup_filled_form(&mut self) -> Result<(), String> {
        self.setup_dynamic_form()?;
        self.fill_form_valid_input()
    }

    /// Fresh load → submitting indicator showing.
    pub fn setup_submitting_state(&mut self) -> Result<(), String> {
        self.setup_filled_form()?;
        self.click_submit_and_wait_for_submitting()
    }

    /// Fresh load → success confirmation showing.
    pub fn setup_success_state(&mut self) -> Result<(), String> {
        self.setup_submitting_state()?;
        self.wait_for_success()
    }

    /// Fresh load → rollback/server-error message showing.
    pub fn setup_rollback_state(&mut self) -> Result<(), String> {
        self.setup_success_state()?;
        self.click_submit_again_and_wait_for_rollback()
    }

    /// Click the canvas file input named `label`, then select the file at
    /// `path` in the hidden `<input type="file">` the way a user would in the
    /// native picker (CDP `DOM.setFileInputFiles`).  The click makes Wasm raise
    /// the pick request, the host bridge records which input asked, and the
    /// file selection fires the input's `change` event.
    /// Assumes the page is showing a `file_input` control.
    pub fn choose_file(&mut self, label: &str, path: &str) -> Result<(), String> {
        let mut cdp = CdpClient::new(&mut self.ws);
        click_named(&mut cdp, label)?;
        // Let the frame loop turn the click into a pick request and open the
        // hidden input.
        thread::sleep(Duration::from_millis(300));
        tick_app(&mut cdp)?;
        // Resolve the hidden input to a remote object, then hand it to DOM.
        let obj = cdp.call(
            "Runtime.evaluate",
            "{\"expression\":\"document.querySelector('input[type=file][data-wham-file-input]')\"}",
        )?;
        let object_id = obj
            .pointer("/result/result/objectId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                format!(
                    "hidden file input not found: {}",
                    obj.pointer("/result")
                        .map(|v| v.to_string())
                        .unwrap_or_default()
                )
            })?
            .to_string();
        let path_json = serde_json::to_string(path).map_err(|e| e.to_string())?;
        cdp.call(
            "DOM.setFileInputFiles",
            &format!(
                "{{\"objectId\":\"{}\",\"files\":[{}]}}",
                object_id, path_json
            ),
        )?;
        Ok(())
    }

    /// Evaluate a JavaScript expression in the page and return its string value.
    /// Used to read DOM attributes that Chromium's accessibility tree has no
    /// property for, such as `aria-sort`.
    pub fn eval(&mut self, expr: &str) -> Result<String, String> {
        CdpClient::new(&mut self.ws).eval_str(expr)
    }

    /// Render a frame, then read the page's accessibility tree from Chromium
    /// with CDP `Accessibility.getFullAXTree`. This is what a screen reader
    /// would see, so it covers the DOM mirror and not the canvas.
    pub fn accessibility_tree(&mut self) -> Result<Vec<AxNode>, String> {
        let mut cdp = CdpClient::new(&mut self.ws);
        tick_app(&mut cdp)?;
        // Let the next animation frame update the DOM mirror from the tree.
        thread::sleep(Duration::from_millis(300));
        cdp.call("Accessibility.enable", "{}")?;
        let resp = cdp.call("Accessibility.getFullAXTree", "{}")?;
        let nodes = resp
            .pointer("/result/nodes")
            .and_then(|v| v.as_array())
            .ok_or_else(|| format!("no nodes in AX tree: {}", resp))?;
        let text = |v: Option<&Value>| -> String {
            match v.and_then(|v| v.pointer("/value")) {
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
                None => String::new(),
            }
        };
        Ok(nodes
            .iter()
            .map(|n| AxNode {
                node_id: n["nodeId"].as_str().unwrap_or_default().to_string(),
                parent_id: n["parentId"].as_str().map(str::to_string),
                role: text(n.get("role")),
                name: text(n.get("name")),
                ignored: n["ignored"].as_bool().unwrap_or(false),
                properties: n["properties"]
                    .as_array()
                    .map(|props| {
                        props
                            .iter()
                            .map(|p| {
                                (
                                    p["name"].as_str().unwrap_or_default().to_string(),
                                    text(p.get("value")),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            })
            .collect())
    }

    /// Wait until the demo app has received a file and return it as JSON
    /// `{"name":..,"type":..,"bytes":[..]}`.
    pub fn wait_for_received_file(&mut self, timeout: Duration) -> Result<String, String> {
        let mut cdp = CdpClient::new(&mut self.ws);
        let expr = "(function(){const f=window.__app.received_file(); return f ? JSON.stringify({name:f.name,type:f.type,bytes:Array.from(f.bytes)}) : \"\";})()";
        let start = Instant::now();
        while start.elapsed() < timeout {
            tick_app(&mut cdp)?;
            let json = cdp.eval_str(expr)?;
            if !json.is_empty() {
                return Ok(json);
            }
            thread::sleep(Duration::from_millis(100));
        }
        Err("timeout waiting for the app to receive a file".to_string())
    }

    /// Take a screenshot and optionally run a visual regression check.
    /// Returns any regression errors via `regression_errors`.
    pub fn take_screenshot(
        &mut self,
        name: &str,
        regression_errors: &mut Vec<String>,
    ) -> Result<(), String> {
        let mut cdp = CdpClient::new(&mut self.ws);
        // Tick the app a few more times and wait for the compositor to flush
        // the WebGL frame to the surface before capturing.  Without this the
        // screenshot races against the GPU pipeline and may show the previous
        // frame, making all captures look identical.
        for _ in 0..3 {
            let _ = cdp.eval_void(
                "window.__app && (window.__a11y = window.__app.frame(performance.now()))",
            );
        }
        thread::sleep(Duration::from_millis(150));
        take_screenshot(&mut cdp, &self.screenshot_dir, name, regression_errors)
    }
}

impl Drop for BrowserSession {
    fn drop(&mut self) {
        if let Some(ref mut child) = self.chrome {
            let _ = child.kill();
        }
        if let Some(ref mut child) = self.server {
            let _ = child.kill();
        }
        if let Some(ref dir) = self.profile_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Capture a full-page PNG screenshot via CDP, write it to disk, and
/// optionally compare against a visual baseline.
///
/// If `screenshot_dir` is `None` the call is a no-op (returns `Ok(())`).
/// When `CDP_UPDATE_BASELINES=1`, the captured screenshot is copied to the
/// baseline directory instead of being compared.
fn take_screenshot(
    cdp: &mut CdpClient,
    screenshot_dir: &Option<std::path::PathBuf>,
    name: &str,
    regression_errors: &mut Vec<String>,
) -> Result<(), String> {
    let dir = match screenshot_dir {
        Some(d) => d,
        None => return Ok(()),
    };
    // Ask Chromium for a PNG screenshot (base64 encoded).
    let id = cdp.next_id;
    cdp.next_id += 1;
    let msg = format!(
        "{{\"id\":{},\"method\":\"Page.captureScreenshot\",\"params\":{{\"format\":\"png\",\"fromSurface\":true}}}}",
        id
    );
    cdp.ws.send_text(&msg)?;
    let resp = cdp.wait_for_id(id, Duration::from_secs(10))?;
    let b64 = resp
        .pointer("/result/data")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "screenshot data missing".to_string())?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| format!("screenshot decode: {}", e))?;
    std::fs::create_dir_all(dir).map_err(|e| format!("screenshot dir: {}", e))?;
    let path = dir.join(format!("{}.png", name));
    std::fs::write(&path, &bytes).map_err(|e| format!("screenshot write: {}", e))?;
    println!("[screenshot] saved {}", path.display());

    // Visual regression: update baseline or compare.
    if pixel_diff::should_update_baselines() {
        pixel_diff::update_baseline(&path, name)?;
    } else {
        match pixel_diff::compare_screenshot(&bytes, name, dir) {
            Ok(_) => {} // pass or no baseline
            Err(e) => {
                // Collect regression errors instead of failing immediately,
                // so all screenshots are captured before the test reports.
                regression_errors.push(e);
            }
        }
    }

    Ok(())
}

pub fn run(config: Config) -> Result<(), String> {
    let mut session = BrowserSession::launch(&config)?;
    let mut regression_errors: Vec<String> = Vec::new();

    // Step 1 — initial load
    session.navigate_to_app()?;
    session.take_screenshot("01_loaded", &mut regression_errors)?;

    // Step 2 — open the Dynamic Validation form
    session.open_dynamic_form()?;
    session.take_screenshot("02_dynamic_form", &mut regression_errors)?;

    // Step 3 — fill in valid input
    session.fill_form_valid_input()?;
    session.take_screenshot("03_filled_form", &mut regression_errors)?;

    // Step 4 — submit and capture the submitting indicator
    session.click_submit_and_wait_for_submitting()?;
    session.take_screenshot("04_submitting", &mut regression_errors)?;

    // Step 5 — wait for success confirmation
    session.wait_for_success()?;
    session.take_screenshot("05_success", &mut regression_errors)?;

    // Step 6 — re-submit to trigger server error rollback
    session.click_submit_again_and_wait_for_rollback()?;
    session.take_screenshot("06_rollback", &mut regression_errors)?;

    // Report visual regression failures after all screenshots are captured.
    if !regression_errors.is_empty() {
        let count = regression_errors.len();
        let details = regression_errors.join("\n  ");
        return Err(format!(
            "{} visual regression(s) detected:\n  {}",
            count, details
        ));
    }

    Ok(())
}

/// Bind to port 0 and let the OS assign a free port, then return it.
fn find_free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("find_free_port: bind failed")
        .local_addr()
        .expect("find_free_port: local_addr failed")
        .port()
}

/// Replace the port number in a URL like `http://127.0.0.1:8000/path` with
/// `new_port`.  If no port is present the URL is returned unchanged.
fn replace_port_in_url(url: &str, new_port: u16) -> String {
    // Match "://host:port" and replace only the port digits.
    if let Some(authority_start) = url.find("://") {
        let after = &url[authority_start + 3..];
        if let Some(colon) = after.find(':') {
            let port_start = authority_start + 3 + colon + 1;
            let port_end = url[port_start..]
                .find(|c: char| !c.is_ascii_digit())
                .map(|n| port_start + n)
                .unwrap_or(url.len());
            return format!("{}{}{}", &url[..port_start], new_port, &url[port_end..]);
        }
    }
    url.to_string()
}

fn start_server(port: u16) -> Result<Child, String> {
    match spawn_server("python3", port) {
        Ok(child) => Ok(child),
        Err(err) if err.kind() == ErrorKind::NotFound => {
            spawn_server("python", port).map_err(|e| format!("server start failed: {}", e))
        }
        Err(err) => Err(format!("server start failed: {}", err)),
    }
}

fn spawn_server(bin: &str, port: u16) -> std::io::Result<Child> {
    let mut web_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    web_root.push("..");
    web_root.push("..");
    web_root.push("examples");
    web_root.push("web");
    let mut cmd = Command::new(bin);
    cmd.arg("-m").arg("http.server").arg(port.to_string());
    cmd.current_dir(web_root);
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    cmd.spawn()
}

fn start_chrome_with_retry(
    port: u16,
    headless: bool,
    target_url: &str,
) -> Result<(Child, std::path::PathBuf, String), String> {
    if !headless {
        let (child, dir) = start_chrome(port, None)?;
        let ws_url = wait_for_ws_url(port, target_url, Duration::from_secs(5))?;
        return Ok((child, dir, ws_url));
    }

    let headless_args = ["--headless=new", "--headless"];
    let mut last_err = None;
    for headless_arg in headless_args {
        let (mut child, dir) = start_chrome(port, Some(headless_arg))?;
        match wait_for_ws_url(port, target_url, Duration::from_secs(5)) {
            Ok(ws_url) => return Ok((child, dir, ws_url)),
            Err(err) => {
                let _ = child.kill();
                last_err = Some(err);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| "chrome start failed".to_string()))
}

fn start_chrome(
    port: u16,
    headless_arg: Option<&str>,
) -> Result<(Child, std::path::PathBuf), String> {
    let chrome_bin = find_chrome_bin().ok_or_else(|| "chrome binary not found".to_string())?;
    let profile_dir = new_profile_dir()?;
    let mut cmd = Command::new(chrome_bin);
    cmd.arg(format!("--remote-debugging-port={}", port))
        .arg("--window-size=1280,720")
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check");
    if let Some(arg) = headless_arg {
        cmd.arg(arg);
    }
    cmd.arg("about:blank");
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    let child = cmd
        .spawn()
        .map_err(|e| format!("chrome start failed: {}", e))?;
    Ok((child, profile_dir))
}

fn new_profile_dir() -> Result<std::path::PathBuf, String> {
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

fn find_chrome_bin() -> Option<String> {
    if let Ok(bin) = env::var("CDP_CHROME_BIN") {
        return Some(bin);
    }
    let candidates = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "google-chrome",
        "chromium",
        "chrome",
    ];
    for cand in candidates {
        if which(cand).is_some() {
            return Some(cand.to_string());
        }
    }
    None
}

fn which(bin: &str) -> Option<String> {
    if bin.contains('/') {
        if std::path::Path::new(bin).exists() {
            return Some(bin.to_string());
        }
        return None;
    }
    let path = env::var("PATH").ok()?;
    for entry in path.split(':') {
        let candidate = format!("{}/{}", entry, bin);
        if std::path::Path::new(&candidate).exists() {
            return Some(candidate);
        }
    }
    None
}

fn fetch_ws_url(port: u16, target_url: &str) -> Result<String, String> {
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
            if entry_type == "page" {
                if fallback_page.is_none() {
                    fallback_page = Some(ws.clone());
                }
                if url.starts_with("http://127.0.0.1:8000") {
                    return Ok(ws);
                }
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

/// How long one HTTP call, one WebSocket handshake, or one write may take.
const IO_TIMEOUT: Duration = Duration::from_secs(2);

/// GET a text body from one of Chromium's /json endpoints through `ureq`.
fn http_get_text(url: &str) -> Result<String, String> {
    ureq::AgentBuilder::new()
        .timeout(IO_TIMEOUT)
        .build()
        .get(url)
        .call()
        .map_err(|e| format!("http get {}: {}", url, e))?
        .into_string()
        .map_err(|e| format!("http read {}: {}", url, e))
}

fn extract_ws_from_target(entry: &Value) -> Option<String> {
    if let Some(ws) = entry.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) {
        return Some(ws.to_string());
    }
    let devtools = entry.get("devtoolsFrontendUrl").and_then(|v| v.as_str())?;
    let ws_idx = devtools.find("ws=")? + 3;
    let ws_rest = &devtools[ws_idx..];
    let ws_end = ws_rest.find('&').unwrap_or(ws_rest.len());
    Some(format!("ws://{}", &ws_rest[..ws_end]))
}

#[derive(serde::Deserialize)]
struct Bounds {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

fn click_named(cdp: &mut CdpClient, name: &str) -> Result<(), String> {
    let bounds = find_bounds(cdp, name)?;
    let x = bounds.x + bounds.w * 0.5;
    let y = bounds.y + bounds.h * 0.5;
    tap_app(cdp, x, y)
}

fn find_bounds(cdp: &mut CdpClient, name: &str) -> Result<Bounds, String> {
    let needle = name.replace('\\', "\\\\").replace('"', "\\\"");
    let expr = format!(
        "(function(){{const target=\"{}\";const walk=(n)=>{{if(!n)return null; if((n.name && n.name.includes(target)) || (n.value && n.value.includes(target)))return n.bounds; for(const c of (n.children||[])){{const r=walk(c); if(r)return r;}} return null;}}; const b=walk(window.__a11y && window.__a11y.root); return b ? JSON.stringify(b) : \"\";}})()",
        needle
    );
    let json = cdp.eval_str(&expr)?;
    if json.is_empty() {
        let names = cdp
            .eval_str(
                "(function(){const out=[];const walk=(n)=>{if(!n)return; if(n.name)out.push(n.name); (n.children||[]).forEach(walk);}; walk(window.__a11y && window.__a11y.root); return out.join(' | ');})()",
            )
            .unwrap_or_else(|_| "names unavailable".to_string());
        let mut preview = names;
        if preview.len() > 200 {
            preview.truncate(200);
        }
        return Err(format!(
            "a11y node not found: {} (names: {})",
            name, preview
        ));
    }
    serde_json::from_str(&json).map_err(|e| format!("bounds parse error: {}", e))
}

fn tap_app(cdp: &mut CdpClient, x: f32, y: f32) -> Result<(), String> {
    let expr = format!(
        "window.__app && (window.__app.handle_pointer_down({x},{y},0,false,false,false,false), window.__app.handle_pointer_up({x},{y},0,false,false,false,false))",
        x = x,
        y = y
    );
    cdp.eval_void(&expr)
}

fn tick_app(cdp: &mut CdpClient) -> Result<(), String> {
    cdp.eval_void("window.__app && (window.__a11y = window.__app.frame(performance.now()))")
}

fn wait_for_a11y(cdp: &mut CdpClient, needle: &str, timeout: Duration) -> Result<(), String> {
    wait_for_eval_contains(
        cdp,
        "(function(){const out=[];const walk=(n)=>{if(!n)return; if(n.name)out.push(n.name); if(n.value)out.push(n.value); (n.children||[]).forEach(walk);}; walk(window.__a11y && window.__a11y.root); return out.join(' | ');})()",
        needle,
        timeout,
    )
}

fn wait_for_eval_contains(
    cdp: &mut CdpClient,
    expr: &str,
    needle: &str,
    timeout: Duration,
) -> Result<(), String> {
    let start = Instant::now();
    let mut last_err: Option<String> = None;
    while start.elapsed() < timeout {
        if let Err(err) =
            cdp.eval_void("window.__app && (window.__a11y = window.__app.frame(performance.now()))")
        {
            last_err = Some(err);
        }
        if let Ok(value) = cdp.eval_str(expr) {
            if value.contains(needle) {
                return Ok(());
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    let diag = cdp
        .eval_str(
            "JSON.stringify({ready:document.readyState,href:location.href,hasApp:!!window.__app,hasA11y:!!window.__a11y})",
        )
        .unwrap_or_else(|_| "diag unavailable".to_string());
    let names = cdp
        .eval_str(
            "(function(){const out=[];const walk=(n)=>{if(!n)return; if(n.name)out.push(n.name); (n.children||[]).forEach(walk);}; walk(window.__a11y && window.__a11y.root); return out.join(' | ');})()",
        )
        .unwrap_or_else(|_| "names unavailable".to_string());
    let mut names_preview = names;
    if names_preview.len() > 200 {
        names_preview.truncate(200);
    }
    if let Some(err) = last_err {
        return Err(format!(
            "timeout waiting for '{}' (diag: {}) (names: {}) (last eval err: {})",
            needle, diag, names_preview, err
        ));
    }
    Err(format!(
        "timeout waiting for '{}' (diag: {}) (names: {})",
        needle, diag, names_preview
    ))
}

/// The CDP connection. `tungstenite` does the handshake and the framing.
/// It sends a random Sec-WebSocket-Key on each connection. It refuses a server
/// whose Sec-WebSocket-Accept does not match that key. It masks each frame
/// with a fresh random mask.
struct WebSocket {
    socket: tungstenite::WebSocket<TcpStream>,
}

impl WebSocket {
    fn connect(ws_url: &str) -> Result<Self, String> {
        let uri: tungstenite::http::Uri = ws_url
            .parse()
            .map_err(|e| format!("ws url {}: {}", ws_url, e))?;
        if uri.scheme_str() != Some("ws") {
            return Err("only ws:// supported".to_string());
        }
        let host = uri
            .host()
            .ok_or_else(|| format!("ws url has no host: {}", ws_url))?
            .trim_start_matches('[')
            .trim_end_matches(']');
        let port = uri.port_u16().unwrap_or(80);
        let stream = TcpStream::connect((host, port)).map_err(|e| format!("ws connect: {}", e))?;
        stream
            .set_read_timeout(Some(IO_TIMEOUT))
            .map_err(|e| format!("ws timeout: {}", e))?;
        stream
            .set_write_timeout(Some(IO_TIMEOUT))
            .map_err(|e| format!("ws timeout: {}", e))?;
        let (socket, _response) = tungstenite::client(ws_url, stream).map_err(|e| match e {
            tungstenite::HandshakeError::Failure(e) => format!("ws handshake: {}", e),
            tungstenite::HandshakeError::Interrupted(_) => "ws handshake timed out".to_string(),
        })?;
        Ok(Self { socket })
    }

    fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.socket
            .send(tungstenite::Message::text(text))
            .map_err(|e| format!("ws send: {}", e))
    }

    /// Wait up to `timeout` for one message. Returns `None` when none arrives,
    /// or when the message is not text.
    fn read_text(&mut self, timeout: Duration) -> Result<Option<String>, String> {
        self.socket
            .get_mut()
            .set_read_timeout(Some(timeout))
            .map_err(|e| format!("ws timeout: {}", e))?;
        match self.socket.read() {
            Ok(tungstenite::Message::Text(text)) => Ok(Some(text.as_str().to_string())),
            Ok(_) => Ok(None),
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                Ok(None)
            }
            Err(e) => Err(format!("ws read: {}", e)),
        }
    }
}

struct CdpClient<'a> {
    ws: &'a mut WebSocket,
    next_id: u64,
}

impl<'a> CdpClient<'a> {
    fn new(ws: &'a mut WebSocket) -> Self {
        Self { ws, next_id: 1 }
    }

    fn send(&mut self, method: &str, params: &str) -> Result<u64, String> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = format!(
            "{{\"id\":{},\"method\":\"{}\",\"params\":{}}}",
            id, method, params
        );
        self.ws.send_text(&msg)?;
        let _ = self.wait_for_id(id, Duration::from_secs(5))?;
        Ok(id)
    }

    /// Send a CDP command and return its full response.
    fn call(&mut self, method: &str, params: &str) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = format!(
            "{{\"id\":{},\"method\":\"{}\",\"params\":{}}}",
            id, method, params
        );
        self.ws.send_text(&msg)?;
        let resp = self.wait_for_id(id, Duration::from_secs(5))?;
        if let Some(err) = resp.get("error") {
            return Err(format!("{} failed: {}", method, err));
        }
        Ok(resp)
    }

    fn eval_str(&mut self, expr: &str) -> Result<String, String> {
        let id = self.next_id;
        self.next_id += 1;
        let params = format!(
            "{{\"expression\":\"{}\",\"returnByValue\":true}}",
            expr.replace('\\', "\\\\").replace('"', "\\\"")
        );
        let msg = format!(
            "{{\"id\":{},\"method\":\"Runtime.evaluate\",\"params\":{}}}",
            id, params
        );
        self.ws.send_text(&msg)?;
        let resp = self.wait_for_id(id, Duration::from_secs(2))?;
        extract_eval_value(&resp)
    }

    fn eval_void(&mut self, expr: &str) -> Result<(), String> {
        let id = self.next_id;
        self.next_id += 1;
        let params = format!(
            "{{\"expression\":\"{}\",\"returnByValue\":false}}",
            expr.replace('\\', "\\\\").replace('"', "\\\"")
        );
        let msg = format!(
            "{{\"id\":{},\"method\":\"Runtime.evaluate\",\"params\":{}}}",
            id, params
        );
        self.ws.send_text(&msg)?;
        let resp = self.wait_for_id(id, Duration::from_secs(2))?;
        if let Some(err) = resp.get("error") {
            return Err(format!("eval error: {}", err));
        }
        if let Some(err) = resp.pointer("/result/exceptionDetails") {
            return Err(format!("eval exception: {}", err));
        }
        Ok(())
    }

    fn wait_for_id(&mut self, id: u64, timeout: Duration) -> Result<Value, String> {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if let Some(msg) = self.ws.read_text(Duration::from_millis(100))? {
                if let Ok(val) = serde_json::from_str::<Value>(&msg) {
                    if val.get("id").and_then(|v| v.as_u64()) == Some(id) {
                        return Ok(val);
                    }
                }
            }
        }
        Err(format!("cdp response timeout for {}", id))
    }
}

fn extract_eval_value(resp: &Value) -> Result<String, String> {
    if let Some(value) = resp.pointer("/result/result/value") {
        if let Some(text) = value.as_str() {
            return Ok(text.to_string());
        }
        return Ok(value.to_string());
    }
    if let Some(desc) = resp.pointer("/result/result/description") {
        if let Some(text) = desc.as_str() {
            return Ok(text.to_string());
        }
        return Ok(desc.to_string());
    }
    if let Some(err) = resp.get("error") {
        return Err(format!("eval error: {}", err));
    }
    if let Some(err) = resp.pointer("/result/exceptionDetails") {
        return Err(format!("eval exception: {}", err));
    }
    Err("eval value missing".to_string())
}
