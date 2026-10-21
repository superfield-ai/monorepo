//! Finding and starting Chromium, and connecting to its CDP endpoint.
//!
//! The browser is found in this order: `CDP_CHROME_BIN`, the pinned Chrome for
//! Testing build under the cdp-runner cache ([`crate::pin`]), the newest
//! Playwright build under `~/.cache/ms-playwright`, then `PATH`.

use crate::pin;
use crate::transport::{extract_ws_from_target, http_get_text};
use serde_json::Value;
use std::env;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How Chromium is started.
#[derive(Clone, Debug)]
pub struct LaunchOptions {
    /// Remote debugging port. `0` lets Chromium choose one and report it
    /// in `DevToolsActivePort`.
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

/// How long Chromium has to open its debug port and show the page.
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(10);

/// The file in the profile directory that holds Chromium's stderr.
const STDERR_FILE: &str = "chrome-stderr.log";

/// How many lines of Chromium's stderr a failed launch reports.
const STDERR_TAIL_LINES: usize = 20;

/// Start Chromium at `target_url` and return the CDP WebSocket URL of that page.
/// In headless mode `--headless=new` is tried first, then the old `--headless`.
pub(crate) fn start_chrome_with_retry(
    options: &LaunchOptions,
    target_url: &str,
) -> Result<LaunchedChrome, String> {
    let bin = match &options.chrome_bin {
        Some(bin) => bin.clone(),
        None => find_chrome_bin().ok_or_else(|| NO_BROWSER.to_string())?,
    };
    if !options.headless {
        return launch_once(&bin, options, None, target_url, LAUNCH_TIMEOUT);
    }

    let mut last_err = None;
    for headless_arg in ["--headless=new", "--headless"] {
        match launch_once(
            &bin,
            options,
            Some(headless_arg),
            target_url,
            LAUNCH_TIMEOUT,
        ) {
            Ok(launched) => return Ok(launched),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| "chrome start failed".to_string()))
}

/// Start one Chromium and wait for its page. On failure Chromium is killed,
/// its profile removed, and the error carries the tail of its stderr.
fn launch_once(
    bin: &Path,
    options: &LaunchOptions,
    headless_arg: Option<&str>,
    target_url: &str,
    timeout: Duration,
) -> Result<LaunchedChrome, String> {
    let (mut child, profile_dir) =
        start_chrome(bin, options.port, options.window, headless_arg, target_url)?;
    let deadline = Instant::now() + timeout;
    let result = wait_for_debug_port(&mut child, &profile_dir, options.port, deadline)
        .and_then(|port| wait_for_ws_url(&mut child, port, target_url, deadline));
    match result {
        Ok(ws_url) => Ok(LaunchedChrome {
            child,
            profile_dir,
            ws_url,
        }),
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            let err = with_stderr_tail(err, &profile_dir);
            let _ = std::fs::remove_dir_all(&profile_dir);
            Err(err)
        }
    }
}

/// Start Chromium with `--remote-debugging-port=<port>`. Port `0` lets
/// Chromium choose its own port and write it to `DevToolsActivePort`, so no
/// port is picked here and released before Chromium binds it.
fn start_chrome(
    bin: &Path,
    port: u16,
    window: (u32, u32),
    headless_arg: Option<&str>,
    target_url: &str,
) -> Result<(Child, PathBuf), String> {
    let profile_dir = new_profile_dir()?;
    let stderr = std::fs::File::create(profile_dir.join(STDERR_FILE))
        .map_err(|e| format!("chrome stderr file: {}", e))?;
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
        .stderr(Stdio::from(stderr));
    let child = cmd.spawn().map_err(|e| {
        let _ = std::fs::remove_dir_all(&profile_dir);
        format!("chrome start failed ({}): {}", bin.display(), e)
    })?;
    Ok((child, profile_dir))
}

/// Make a new, empty profile directory. Chromium locks its user-data-dir, so
/// two launches must never share one. The name holds the pid, a process-wide
/// counter, and the nanoseconds, and `create_dir` refuses a name that exists.
fn new_profile_dir() -> Result<PathBuf, String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    loop {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| format!("time error: {}", e))?
            .as_nanos();
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("cdp-runner-profile-{}-{}-{}", pid, n, nanos));
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("profile dir {}: {}", dir.display(), e)),
        }
    }
}

/// Fail at once when Chromium has already exited.
fn check_alive(child: &mut Child) -> Result<(), String> {
    match child.try_wait() {
        Ok(Some(status)) => Err(format!(
            "chrome exited with {} before opening the debug port",
            status
        )),
        Ok(None) => Ok(()),
        Err(e) => Err(format!("chrome status: {}", e)),
    }
}

/// The debug port: `port` itself, or for `0` the first line of the
/// `DevToolsActivePort` file Chromium writes in its profile directory.
fn wait_for_debug_port(
    child: &mut Child,
    profile_dir: &Path,
    port: u16,
    deadline: Instant,
) -> Result<u16, String> {
    if port != 0 {
        return Ok(port);
    }
    let file = profile_dir.join("DevToolsActivePort");
    loop {
        check_alive(child)?;
        if let Some(port) = std::fs::read_to_string(&file)
            .ok()
            .and_then(|text| text.lines().next()?.trim().parse::<u16>().ok())
        {
            return Ok(port);
        }
        if Instant::now() >= deadline {
            return Err(format!("chrome wrote no {}", file.display()));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Append the last lines of Chromium's stderr to a launch error.
fn with_stderr_tail(err: String, profile_dir: &Path) -> String {
    let text = std::fs::read_to_string(profile_dir.join(STDERR_FILE)).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    let tail = &lines[lines.len().saturating_sub(STDERR_TAIL_LINES)..];
    if tail.is_empty() {
        return format!("{} (chrome stderr was empty)", err);
    }
    format!(
        "{}\nchrome stderr (last {} lines):\n{}",
        err,
        tail.len(),
        tail.join("\n")
    )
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

fn wait_for_ws_url(
    child: &mut Child,
    port: u16,
    target_url: &str,
    deadline: Instant,
) -> Result<String, String> {
    loop {
        check_alive(child)?;
        match fetch_ws_url(port, target_url) {
            Ok(url) => return Ok(url),
            Err(err) => {
                if Instant::now() >= deadline {
                    return Err(err);
                }
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn profile_dirs_from_eight_threads_are_distinct() {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                thread::spawn(|| {
                    (0..1000)
                        .map(|_| new_profile_dir().expect("profile dir"))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let all: Vec<PathBuf> = handles
            .into_iter()
            .flat_map(|h| h.join().expect("thread"))
            .collect();
        let distinct: HashSet<&PathBuf> = all.iter().collect();
        for dir in &distinct {
            let _ = std::fs::remove_dir_all(dir);
        }
        assert_eq!(distinct.len(), 8000, "profile dirs were reused");
    }

    /// Write an executable shell script that stands in for Chromium.
    fn fake_chrome(name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let dir = new_profile_dir().expect("script dir");
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{}\n", body)).expect("write script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        path
    }

    const PROFILE_FROM_ARGS: &str = r#"for a in "$@"; do case "$a" in --user-data-dir=*) d="${a#--user-data-dir=}";; esac; done"#;

    #[test]
    fn port_zero_reads_the_port_chrome_wrote() {
        let script = fake_chrome(
            "chrome-port",
            &format!(
                "{}\nprintf '9\\n/devtools/browser/x\\n' > \"$d/DevToolsActivePort\"\nexec sleep 30",
                PROFILE_FROM_ARGS
            ),
        );
        let options = LaunchOptions {
            port: 0,
            headless: false,
            window: (100, 100),
            chrome_bin: None,
        };
        let err = match launch_once(
            &script,
            &options,
            None,
            "about:blank",
            Duration::from_secs(2),
        ) {
            Ok(_) => panic!("a fake chrome serves nothing"),
            Err(err) => err,
        };
        assert!(
            err.contains("127.0.0.1:9/json/list"),
            "port was not read from DevToolsActivePort: {}",
            err
        );
    }

    #[test]
    fn early_exit_is_reported_at_once_with_the_stderr_tail() {
        let script = fake_chrome(
            "chrome-exit",
            "i=1; while [ $i -le 25 ]; do echo \"line $i\" >&2; i=$((i+1)); done; echo boom >&2; exit 7",
        );
        let options = LaunchOptions {
            port: 0,
            headless: false,
            window: (100, 100),
            chrome_bin: None,
        };
        let start = Instant::now();
        let err = match launch_once(
            &script,
            &options,
            None,
            "about:blank",
            Duration::from_secs(60),
        ) {
            Ok(_) => panic!("a fake chrome exits at once"),
            Err(err) => err,
        };
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "waited for the timeout"
        );
        assert!(err.contains("exited with"), "{}", err);
        assert!(err.contains("exit status: 7"), "{}", err);
        assert!(err.contains("boom"), "{}", err);
        assert!(err.contains("line 7"), "{}", err);
        assert!(!err.contains("line 6\n"), "more than 20 lines: {}", err);
    }
}
