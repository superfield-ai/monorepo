//! A real headless Chromium for a test, driven over the Chrome DevTools Protocol.
//!
//! The binary is `CDP_CHROME_BIN`, or else the newest Playwright build under `~/.cache/ms-playwright`.
//! A test that finds neither fails; it never skips and never downloads a browser. Each browser gets a
//! fresh profile directory, so IndexedDB, cookies, and storage start empty. Chromium binds
//! `--remote-debugging-port=0` and writes the port it took to `DevToolsActivePort` in the profile, so no
//! test picks a port. The protocol runs over a bought websocket client (`tungstenite`); this file only
//! writes CDP JSON messages. Dropping the browser closes it and removes its profile.

use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

/// How long one protocol call, or one wait for the page, may take.
const PATIENCE: Duration = Duration::from_secs(30);

/// The Chromium binary: `CDP_CHROME_BIN`, or the newest Playwright build. Panics when there is none.
pub fn chrome_bin() -> PathBuf {
    if let Ok(bin) = std::env::var("CDP_CHROME_BIN") {
        let path = PathBuf::from(&bin);
        assert!(
            path.is_file(),
            "CDP_CHROME_BIN={bin} is not a file. Point it at a Chromium or Chrome binary."
        );
        return path;
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let root = Path::new(&home).join(".cache/ms-playwright");
    // (revision, full browser before headless shell, path), newest first.
    let mut found: Vec<(u64, bool, PathBuf)> = Vec::new();
    for dir in std::fs::read_dir(&root).into_iter().flatten().flatten() {
        let name = dir.file_name().to_string_lossy().into_owned();
        if !name.starts_with("chromium") {
            continue;
        }
        let rev = name
            .rsplit('-')
            .next()
            .and_then(|r| r.parse().ok())
            .unwrap_or(0);
        for sub in std::fs::read_dir(dir.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            let sub_name = sub.file_name().to_string_lossy().into_owned();
            let candidate = if sub_name.starts_with("chrome-headless-shell-linux") {
                sub.path().join("chrome-headless-shell")
            } else if sub_name.starts_with("chrome-linux") {
                sub.path().join("chrome")
            } else {
                continue;
            };
            if candidate.is_file() {
                found.push((rev, !sub_name.contains("headless-shell"), candidate));
            }
        }
    }
    found.sort_by_key(|a| std::cmp::Reverse((a.0, a.1)));
    match found.into_iter().next() {
        Some((_, _, path)) => path,
        None => panic!(
            "\n\nThe browser script tests need Chromium and found none.\n  fix: set CDP_CHROME_BIN to a Chromium or Chrome binary,\n       or install Playwright's build with `npx playwright install chromium` (looked in {}).\n  These tests cannot be skipped.\n",
            root.display()
        ),
    }
}

pub struct Chromium {
    child: Child,
    dir: PathBuf,
    ws: WebSocket<MaybeTlsStream<TcpStream>>,
    next_id: u64,
    /// The page's flattened CDP session.
    session: String,
}

impl Chromium {
    /// Start a headless browser with an empty profile and open one blank page.
    pub fn launch() -> Chromium {
        let bin = chrome_bin();
        let dir = std::env::temp_dir().join(format!(
            "platform-chromium-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let profile = dir.join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let log = std::fs::File::create(dir.join("chrome.log")).unwrap();
        let mut cmd = Command::new(&bin);
        // The headless shell is headless already; a full Chromium is told to be.
        if !bin.to_string_lossy().contains("headless-shell") {
            cmd.arg("--headless=new");
        }
        // The pages are this test's own server on loopback. Containers and hosts without unprivileged
        // user namespaces cannot start Chromium's sandbox.
        let mut child = cmd
            .arg("--no-sandbox")
            .arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-gpu")
            .arg("--disable-dev-shm-usage")
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap_or_else(|e| panic!("start Chromium at {}: {e}", bin.display()));

        // Chromium writes `<port>\n<browser websocket path>` once it listens.
        let started = Instant::now();
        let endpoint = loop {
            let text =
                std::fs::read_to_string(profile.join("DevToolsActivePort")).unwrap_or_default();
            let mut lines = text.lines();
            if let (Some(port), Some(path)) = (lines.next(), lines.next()) {
                if port.parse::<u16>().is_ok() && path.starts_with('/') {
                    break format!("ws://127.0.0.1:{port}{path}");
                }
            }
            if let Some(status) = child.try_wait().unwrap() {
                let log = std::fs::read_to_string(dir.join("chrome.log")).unwrap_or_default();
                let _ = std::fs::remove_dir_all(&dir);
                panic!("Chromium at {} exited: {status}\n{log}", bin.display());
            }
            if started.elapsed() > PATIENCE {
                let _ = child.kill();
                let _ = child.wait();
                let log = std::fs::read_to_string(dir.join("chrome.log")).unwrap_or_default();
                let _ = std::fs::remove_dir_all(&dir);
                panic!(
                    "Chromium at {} never opened its debugging port\n{log}",
                    bin.display()
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let (ws, _) = tungstenite::connect(endpoint.as_str())
            .unwrap_or_else(|e| panic!("connect to Chromium at {endpoint}: {e}"));
        if let MaybeTlsStream::Plain(s) = ws.get_ref() {
            s.set_read_timeout(Some(Duration::from_millis(500)))
                .unwrap();
        }
        let mut browser = Chromium {
            child,
            dir,
            ws,
            next_id: 0,
            session: String::new(),
        };
        let target = browser.send(None, "Target.createTarget", json!({ "url": "about:blank" }));
        let target = target["targetId"].as_str().unwrap().to_string();
        let attached = browser.send(
            None,
            "Target.attachToTarget",
            json!({ "targetId": target, "flatten": true }),
        );
        browser.session = attached["sessionId"].as_str().unwrap().to_string();
        browser
    }

    /// One CDP call on the page. Panics on a protocol error.
    pub fn call(&mut self, method: &str, params: Value) -> Value {
        let session = self.session.clone();
        self.send(Some(&session), method, params)
    }

    /// One CDP call. Returns `result`, or panics with the protocol error.
    fn send(&mut self, session: Option<&str>, method: &str, params: Value) -> Value {
        self.try_send(session, method, params)
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    }

    fn try_send(
        &mut self,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, Value> {
        self.next_id += 1;
        let id = self.next_id;
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = s.into();
        }
        self.ws
            .send(Message::text(msg.to_string()))
            .unwrap_or_else(|e| panic!("send {method}: {e}"));
        let started = Instant::now();
        loop {
            assert!(
                started.elapsed() < PATIENCE,
                "Chromium sent no answer to {method}"
            );
            let text = match self.ws.read() {
                Ok(Message::Text(t)) => t,
                Ok(_) => continue,
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue
                }
                Err(e) => panic!("read the answer to {method}: {e}"),
            };
            let doc: Value = serde_json::from_str(text.as_str()).unwrap();
            // Events have no ID. Answers to other calls cannot arrive: calls are one at a time.
            if doc["id"].as_u64() != Some(id) {
                continue;
            }
            return match doc.get("error") {
                Some(e) => Err(e.clone()),
                None => Ok(doc["result"].clone()),
            };
        }
    }

    /// Navigate the page. Returns once the navigation commits; the page's scripts may still be running.
    pub fn navigate(&mut self, url: &str) {
        let r = self.call("Page.navigate", json!({ "url": url }));
        assert!(
            r.get("errorText").is_none(),
            "navigate to {url}: {}",
            r["errorText"]
        );
    }

    /// Evaluate `expr` in the page, awaiting a promise, and return its value. `Err` carries the exception
    /// or protocol error, which a page that is reloading may raise.
    pub fn try_eval(&mut self, expr: &str) -> Result<Value, String> {
        let session = self.session.clone();
        let r = self
            .try_send(
                Some(&session),
                "Runtime.evaluate",
                json!({ "expression": expr, "awaitPromise": true, "returnByValue": true }),
            )
            .map_err(|e| e.to_string())?;
        if let Some(e) = r.get("exceptionDetails") {
            return Err(e.to_string());
        }
        Ok(r["result"]["value"].clone())
    }

    pub fn eval(&mut self, expr: &str) -> Value {
        self.try_eval(expr)
            .unwrap_or_else(|e| panic!("evaluate {expr}: {e}"))
    }

    /// Evaluate `expr` until it gives something other than `null`, `undefined`, or `false`. Panics with the
    /// page's text when it never does.
    pub fn wait_for(&mut self, what: &str, expr: &str) -> Value {
        let started = Instant::now();
        loop {
            if let Ok(v) = self.try_eval(expr) {
                if !v.is_null() && v != Value::Bool(false) {
                    return v;
                }
            }
            if started.elapsed() > PATIENCE {
                let text = self.try_eval(
                    "location.href + '\\n' + (document.body ? document.body.innerText : '')",
                );
                panic!("timed out waiting for {what}; the page shows {text:?}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Every cookie the browser would send to `url`, as CDP reports them.
    pub fn cookies(&mut self, url: &str) -> Vec<Value> {
        let r = self.call("Network.getCookies", json!({ "urls": [url] }));
        r["cookies"].as_array().cloned().unwrap_or_default()
    }

    pub fn delete_cookie(&mut self, name: &str, url: &str) {
        self.call("Network.deleteCookies", json!({ "name": name, "url": url }));
    }
}

impl Drop for Chromium {
    fn drop(&mut self) {
        // Ask Chromium to close so its helper processes go with it, then make sure.
        self.next_id += 1;
        let close = json!({ "id": self.next_id, "method": "Browser.close" });
        let _ = self.ws.send(Message::text(close.to_string()));
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(5) {
            if let Ok(Some(_)) = self.child.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
