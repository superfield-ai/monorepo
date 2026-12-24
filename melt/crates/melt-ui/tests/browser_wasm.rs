//! Browser test: a real headless Chromium loads the host page from a melt-http server on loopback,
//! and the wasm module starts.
//!
//! The wasm is a hand-encoded module that imports `env.ready` and exports `main`, which calls
//! `ready(42)`. The glue fetches it with `WebAssembly.instantiateStreaming`, which refuses any
//! response that is not `application/wasm`. The glue then calls `GET /report/<outcome>` on the same
//! server, and the test waits for that call. No other server and no browser driver is involved.
//!
//! The binary is `CDP_CHROME_BIN` (set by the CI image), or else the newest Playwright build under
//! `~/.cache/ms-playwright`. A test that finds neither fails. It never skips and never downloads.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use melt_http::{full, header, Router, Server, StatusCode};
use melt_ui::Assets;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};

/// `(module (import "env" "ready" (func (param i32))) (func (export "main") i32.const 42 call 0))`
const WASM: &[u8] = &[
    0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, // magic, version 1
    0x01, 0x08, 0x02, 0x60, 0x01, 0x7f, 0x00, 0x60, 0x00, 0x00, // types: (i32)->(), ()->()
    0x02, 0x0d, 0x01, 0x03, b'e', b'n', b'v', 0x05, b'r', b'e', b'a', b'd', b'y', 0x00,
    0x00, // import env.ready: type 0
    0x03, 0x02, 0x01, 0x01, // one function of type 1
    0x07, 0x08, 0x01, 0x04, b'm', b'a', b'i', b'n', 0x00, 0x01, // export "main" = func 1
    0x0a, 0x08, 0x01, 0x06, 0x00, 0x41, 0x2a, 0x10, 0x00, 0x0b, // body: i32.const 42; call 0
];

const GLUE: &str = r#"export default async function init(url) {
  let outcome;
  try {
    const { instance } = await WebAssembly.instantiateStreaming(fetch(url), {
      env: { ready: (n) => { outcome = "wasm-started-" + n; } },
    });
    instance.exports.main();
  } catch (e) {
    outcome = "wasm-failed-" + e.name;
  }
  await fetch("/report/" + (outcome || "wasm-silent"));
}
"#;

/// How long the page may take to load and report.
const PATIENCE: Duration = Duration::from_secs(60);

/// The Chromium binary: `CDP_CHROME_BIN`, or the newest Playwright build. Panics when there is none.
fn chrome_bin() -> PathBuf {
    if let Ok(bin) = std::env::var("CDP_CHROME_BIN") {
        let path = PathBuf::from(&bin);
        assert!(path.is_file(), "CDP_CHROME_BIN={bin} is not a file");
        return path;
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let root = Path::new(&home).join(".cache/ms-playwright");
    let mut found: Vec<(u64, PathBuf)> = Vec::new();
    for dir in std::fs::read_dir(&root).into_iter().flatten().flatten() {
        let name = dir.file_name().to_string_lossy().into_owned();
        if !name.starts_with("chromium-") {
            continue;
        }
        let rev = name.rsplit('-').next().and_then(|r| r.parse().ok());
        for sub in ["chrome-linux64/chrome", "chrome-linux/chrome"] {
            let bin = dir.path().join(sub);
            if let (Some(rev), true) = (rev, bin.is_file()) {
                found.push((rev, bin));
            }
        }
    }
    found.sort();
    match found.pop() {
        Some((_, bin)) => bin,
        None => panic!(
            "This test needs Chromium and found none. Set CDP_CHROME_BIN, or install \
             Playwright's build with `npx playwright install chromium` (looked in {}). \
             It cannot be skipped.",
            root.display()
        ),
    }
}

/// A headless Chromium with a fresh profile. Dropping it kills the browser and removes the profile.
struct Browser {
    child: Child,
    profile: PathBuf,
}

impl Browser {
    fn open(url: &str, tag: &str) -> Browser {
        let bin = chrome_bin();
        let profile = Path::new(
            &*std::env::current_exe()
                .unwrap()
                .ancestors()
                .nth(3)
                .unwrap()
                .join("tmp")
                .to_str()
                .unwrap()
                .to_owned()
                .leak(),
        )
        .join(format!("melt-ui-chromium-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&profile);
        std::fs::create_dir_all(&profile).unwrap();
        // The page is this test's own server on loopback. Containers without unprivileged user
        // namespaces cannot start Chromium's sandbox.
        let child = Command::new(&bin)
            .arg("--headless=new")
            .arg("--no-sandbox")
            .arg("--disable-gpu")
            .arg("--disable-dev-shm-usage")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("start Chromium at {}: {e}", bin.display()));
        Browser { child, profile }
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}

/// Add `GET /report/:outcome`, which forwards each outcome the page reports to the returned channel.
fn with_report(router: Router) -> (Router, mpsc::UnboundedReceiver<String>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let tx = Arc::new(Mutex::new(tx));
    let router = router.get("/report/:outcome", move |req| {
        let outcome = req.param("outcome").unwrap_or_default().to_string();
        let _ = tx.lock().unwrap().send(outcome);
        async { melt_http::text(StatusCode::OK, "ok") }
    });
    (router, rx)
}

/// Serve `router` on loopback, open it in Chromium, and return the outcome the page reports.
async fn load_in_chromium(router: Router, tag: &str) -> String {
    let (router, mut reports) = with_report(router);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let server = Server::new(router);
    tokio::spawn(async move {
        server
            .serve(listener, async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    let browser = Browser::open(&format!("http://{addr}/"), tag);
    let outcome = tokio::time::timeout(PATIENCE, reports.recv()).await;
    drop(browser);
    let _ = stop.send(());
    outcome
        .expect("the page reported nothing within 60 seconds")
        .expect("report channel closed")
}

#[tokio::test(flavor = "multi_thread")]
async fn chromium_loads_host_page_and_wasm_starts() {
    let router = Assets::new("Sample app", "wham", GLUE, WASM).router();
    let outcome = load_in_chromium(router, "ok").await;
    assert_eq!(outcome, "wasm-started-42");
}

/// Negative control: the same page, with the wasm sent as `text/plain`, must not start. This keeps
/// the test above honest: it passes only because the content type is right.
#[tokio::test(flavor = "multi_thread")]
async fn chromium_refuses_wasm_served_as_text_plain() {
    let assets = Assets::new("Sample app", "wham", GLUE, WASM);
    // Routes match in order, so this one shadows the asset route for the wasm path.
    let router = Router::new().get(assets.wasm_path(), |_| async {
        let mut res = http::Response::new(full(bytes::Bytes::from_static(WASM)));
        res.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("text/plain"),
        );
        res
    });
    let outcome = load_in_chromium(assets.mount(router), "plain").await;
    assert_eq!(outcome, "wasm-failed-TypeError");
}
