//! The Wham demo flows: `examples/web` served by [`StaticServer`], the
//! `?scenario=` pages, and the steps the demo's own tests take. Everything in
//! this file knows the demo app (`window.__app`, `window.__a11y`). The
//! generic library is the `cdp-runner` crate (`crates/cdp-runner`), which this crate drives
//! through [`BrowserSession::cdp`].

use base64::Engine as _;
use cdp_runner::{
    find_chrome_bin, pixel_diff, BrowserSession, CdpClient, LaunchOptions, StaticServer,
};
use serde_json::Value;
use std::env;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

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
/// How the demo runner is configured, from `CDP_*` environment variables.
pub struct Config {
    /// The page to open. When `start_server` is set, its host and port are
    /// replaced with the static server's.
    pub url: String,
    pub port: u16,
    pub headless: bool,
    /// Serve `wham/examples/web` from this process.
    pub start_server: bool,
    /// Optional directory to write PNG screenshots into.
    /// Populated from the `CDP_SCREENSHOT_DIR` env var.
    pub screenshot_dir: Option<PathBuf>,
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
            screenshot_dir: env::var("CDP_SCREENSHOT_DIR").ok().map(PathBuf::from),
        }
    }
}

/// `wham/examples/web`, the demo's host page.
pub fn examples_web_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/web")
}

/// Keep the path and query of `url` and put them under `base`.
fn rebase_url(url: &str, base: &str) -> String {
    let path = url
        .find("://")
        .and_then(|i| url[i + 3..].find('/').map(|j| &url[i + 3 + j..]))
        .unwrap_or("/");
    format!("{base}{path}")
}

/// A [`BrowserSession`] opened on the Wham demo page, with the demo's own steps. It derefs to the
/// session, so the generic role-and-name steps work on it too.
pub struct DemoSession(BrowserSession);

impl std::ops::Deref for DemoSession {
    type Target = BrowserSession;
    fn deref(&self) -> &BrowserSession {
        &self.0
    }
}

impl std::ops::DerefMut for DemoSession {
    fn deref_mut(&mut self) -> &mut BrowserSession {
        &mut self.0
    }
}

impl DemoSession {
    /// Launch Chrome (and optionally the static server for `examples/web`),
    /// connect the CDP WebSocket, and enable the necessary domains. Returns
    /// `Err` if Chrome is not installed; callers translate that into a skip.
    pub fn launch(config: &Config) -> Result<Self, String> {
        let (url, server) = if config.start_server {
            if find_chrome_bin().is_some() {
                crate::bundle::ensure_wasm_bundle()?;
            }
            let server = StaticServer::serve(examples_web_dir())?;
            (rebase_url(&config.url, server.base_url()), Some(server))
        } else {
            (config.url.clone(), None)
        };
        let options = LaunchOptions {
            port: config.port,
            headless: config.headless,
            ..LaunchOptions::default()
        };
        let mut session = BrowserSession::open(&url, &options)?;
        session.screenshot_dir = config.screenshot_dir.clone();
        if let Some(server) = server {
            session.attach_server(server);
        }
        Ok(DemoSession(session))
    }

    /// Navigate to `?scenario=<name>` and wait for the app to be ready.
    /// Drives to a specific demo scenario (sign-in, checkout, notifications).
    pub fn navigate_to_scenario(&mut self, scenario: &str) {
        let base = self
            .0
            .url
            .split('?')
            .next()
            .unwrap_or(&self.0.url)
            .to_string();
        let url = format!("{}?scenario={}", base, scenario);
        let mut cdp = self.0.cdp();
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
        let url = self.0.url.clone();
        let mut cdp = self.0.cdp();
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
        let mut cdp = self.0.cdp();
        click_named(&mut cdp, "Dynamic Validation")?;
        thread::sleep(Duration::from_millis(200));
        wait_for_a11y(&mut cdp, "Username", Duration::from_secs(3))?;
        Ok(())
    }

    /// Click the last widget whose accessible name is exactly `name`, then render two
    /// frames: one to handle the click, one to draw its result.
    pub fn click(&mut self, name: &str) -> Result<(), String> {
        let mut cdp = self.0.cdp();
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
        let mut cdp = self.0.cdp();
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
        let mut cdp = self.0.cdp();
        click_named(&mut cdp, "Submit Profile")?;
        wait_for_a11y(&mut cdp, "Submitting...", Duration::from_secs(2))?;
        Ok(())
    }

    /// Wait for the success confirmation after a submit completes.
    /// Assumes the submitting state is already showing.
    pub fn wait_for_success(&mut self) -> Result<(), String> {
        let mut cdp = self.0.cdp();
        thread::sleep(Duration::from_millis(1100));
        wait_for_a11y(&mut cdp, "Saved successfully.", Duration::from_secs(3))?;
        Ok(())
    }

    /// Click Submit a second time and wait for the server-error rollback message.
    /// Assumes the success state is currently showing.
    pub fn click_submit_again_and_wait_for_rollback(&mut self) -> Result<(), String> {
        let mut cdp = self.0.cdp();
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
        let mut cdp = self.0.cdp();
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

    /// Render a frame, then read the page's accessibility tree from Chromium
    /// with CDP `Accessibility.getFullAXTree`. This is what a screen reader
    /// would see, so it covers the DOM mirror and not the canvas.
    pub fn accessibility_tree(&mut self) -> Result<Vec<AxNode>, String> {
        let mut cdp = self.0.cdp();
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

    // -----------------------------------------------------------------------
    // Generic drivers used by the interaction tests
    // -----------------------------------------------------------------------

    /// Run one app frame so queued events are applied and `window.__a11y` is fresh.
    pub fn tick(&mut self) -> Result<(), String> {
        let mut cdp = self.0.cdp();
        tick_app(&mut cdp)
    }

    /// Press and release a key, by its `KeyboardEvent.code` such as `"Tab"`, `"Space"` or `"Escape"`.
    pub fn press_key(&mut self, code: &str) -> Result<(), String> {
        self.press_key_with(code, false)
    }

    /// Press and release a key with or without Shift held.
    pub fn press_key_with(&mut self, code: &str, shift: bool) -> Result<(), String> {
        let mut cdp = self.0.cdp();
        let code = js_string(code);
        cdp.eval_void(&format!(
            "window.__app && (window.__app.handle_key_down({code},false,false,{shift},false), window.__app.handle_key_up({code},false,false,{shift},false))",
            code = code,
            shift = shift
        ))?;
        tick_app(&mut cdp)
    }

    /// Press and release the left button at `(x, y)` in one frame, as a widget's click detection expects.
    pub fn tap(&mut self, x: f32, y: f32) -> Result<(), String> {
        let mut cdp = self.0.cdp();
        tap_app(&mut cdp, x, y)?;
        tick_app(&mut cdp)?;
        tick_app(&mut cdp)
    }

    /// Press the left button at `(x, y)` and run a frame.
    pub fn pointer_down(&mut self, x: f32, y: f32) -> Result<(), String> {
        let mut cdp = self.0.cdp();
        cdp.eval_void(&format!(
            "window.__app && window.__app.handle_pointer_down({x},{y},0,false,false,false,false)"
        ))?;
        tick_app(&mut cdp)
    }

    /// Move the pointer to `(x, y)` and run a frame.
    pub fn pointer_move(&mut self, x: f32, y: f32) -> Result<(), String> {
        let mut cdp = self.0.cdp();
        cdp.eval_void(&format!(
            "window.__app && window.__app.handle_pointer_move({x},{y},false,false,false,false)"
        ))?;
        tick_app(&mut cdp)
    }

    /// Release the left button at `(x, y)` and run a frame.
    pub fn pointer_up(&mut self, x: f32, y: f32) -> Result<(), String> {
        let mut cdp = self.0.cdp();
        cdp.eval_void(&format!(
            "window.__app && window.__app.handle_pointer_up({x},{y},0,false,false,false,false)"
        ))?;
        tick_app(&mut cdp)
    }

    /// Center of the accessibility node whose name contains `name`.
    pub fn center_of(&mut self, name: &str) -> Result<(f32, f32), String> {
        let mut cdp = self.0.cdp();
        let b = find_bounds(&mut cdp, name)?;
        Ok((b.x + b.w * 0.5, b.y + b.h * 0.5))
    }

    /// Bounds `(x, y, w, h)` of the accessibility node whose name contains `name`.
    pub fn bounds_of(&mut self, name: &str) -> Result<(f32, f32, f32, f32), String> {
        let mut cdp = self.0.cdp();
        let b = find_bounds(&mut cdp, name)?;
        Ok((b.x, b.y, b.w, b.h))
    }

    /// The name of the focused accessibility node, or an empty string.
    pub fn focused_name(&mut self) -> Result<String, String> {
        let mut cdp = self.0.cdp();
        cdp.eval_str(
            "(function(){let out='';const walk=(n)=>{if(!n)return; if(n.state&&n.state.focused&&!out)out=n.name; (n.children||[]).forEach(walk);}; walk(window.__a11y && window.__a11y.root); return out;})()",
        )
    }

    /// The names of the nodes under the first node named exactly `container`, in order.
    pub fn children_of(&mut self, container: &str) -> Result<Vec<String>, String> {
        let mut cdp = self.0.cdp();
        let target = js_string(container);
        let json = cdp.eval_str(&format!(
            "(function(){{const target={target};let found=null;const walk=(n)=>{{if(!n||found)return; if(n.name===target){{found=n;return;}} (n.children||[]).forEach(walk);}}; walk(window.__a11y && window.__a11y.root); return found? JSON.stringify((found.children||[]).map(c=>c.name)) : '[]';}})()"
        ))?;
        serde_json::from_str(&json).map_err(|e| format!("children parse error: {}", e))
    }

    /// The roles of the nodes directly under the root, in order.
    pub fn root_roles(&mut self) -> Result<Vec<String>, String> {
        let mut cdp = self.0.cdp();
        let json = cdp.eval_str(
            "JSON.stringify(((window.__a11y && window.__a11y.root && window.__a11y.root.children)||[]).map(c=>c.role))",
        )?;
        serde_json::from_str(&json).map_err(|e| format!("roles parse error: {}", e))
    }

    /// The value of the first node whose name is exactly `name` and that has a value, or an empty string.
    pub fn value_of(&mut self, name: &str) -> Result<String, String> {
        let mut cdp = self.0.cdp();
        let target = js_string(name);
        cdp.eval_str(&format!(
            "(function(){{const target={target};let out='';const walk=(n)=>{{if(!n||out)return; if(n.name===target&&n.value){{out=n.value;return;}} (n.children||[]).forEach(walk);}}; walk(window.__a11y && window.__a11y.root); return out;}})()"
        ))
    }

    /// Whether any node's name or value contains `needle` after one more frame.
    pub fn has_text(&mut self, needle: &str) -> Result<bool, String> {
        let mut cdp = self.0.cdp();
        tick_app(&mut cdp)?;
        let all = cdp.eval_str(
            "(function(){const out=[];const walk=(n)=>{if(!n)return; if(n.name)out.push(n.name); if(n.value)out.push(n.value); (n.children||[]).forEach(walk);}; walk(window.__a11y && window.__a11y.root); return out.join(' | ');})()",
        )?;
        Ok(all.contains(needle))
    }

    /// Wait until a node's name or value contains `needle`.
    pub fn wait_for_text(&mut self, needle: &str, timeout: Duration) -> Result<(), String> {
        let mut cdp = self.0.cdp();
        wait_for_a11y(&mut cdp, needle, timeout)
    }

    /// Take a screenshot and optionally run a visual regression check.
    /// Returns any regression errors via `regression_errors`.
    pub fn take_screenshot(
        &mut self,
        name: &str,
        regression_errors: &mut Vec<String>,
    ) -> Result<(), String> {
        let screenshot_dir = self.0.screenshot_dir.clone();
        let mut cdp = self.0.cdp();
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
        take_screenshot(&mut cdp, &screenshot_dir, name, regression_errors)
    }

    /// Wait until the demo app has received a file and return it as JSON
    /// `{"name":..,"type":..,"bytes":[..]}`.
    pub fn wait_for_received_file(&mut self, timeout: Duration) -> Result<String, String> {
        let mut cdp = self.0.cdp();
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
    let resp = cdp.call(
        "Page.captureScreenshot",
        "{\"format\":\"png\",\"fromSurface\":true}",
    )?;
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

/// A JavaScript string literal for `text`, quotes included.
fn js_string(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string())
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
pub fn run(config: Config) -> Result<(), String> {
    let mut session = DemoSession::launch(&config)?;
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
