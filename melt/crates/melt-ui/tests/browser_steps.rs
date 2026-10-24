//! Browser test: an external crate drives a melt-http page through wham's
//! `cdp-runner` library. Every step selects its element by accessibility role
//! and name, the way a screen reader would. Nothing here knows about Wham's
//! canvas or `window.__app`.
//!
//! The page is a small record whose lifecycle has four states: Draft,
//! Submitted, Approved, Closed. It has a text field, one button per
//! transition, and a file input that posts the chosen file back to the same
//! melt-http server. The server is this test's own, on loopback.
//!
//! The browser is `CDP_CHROME_BIN`, the pinned Chrome for Testing build, or
//! Playwright's newest Chromium (see `cdp_runner::pin`). A test that finds
//! none fails. It never skips and never downloads.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cdp_runner::{BrowserSession, LaunchOptions, StepError};
use melt_http::{full, header, Router, Server, StatusCode};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

const PAGE: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>Record PO-1042</title></head>
<body>
<h1>Record PO-1042</h1>
<p role="status" id="state">Draft</p>
<p id="alerts"></p>
<label for="owner">Owner</label> <input id="owner" type="text">
<label for="file">Attachment</label> <input id="file" type="file">
<ul aria-label="Attachments" id="attachments"></ul>
<p id="actions"></p>
<script>
const transitions = { Draft: ["Submit", "Submitted"], Submitted: ["Approve", "Approved"], Approved: ["Close", "Closed"] };
const state = document.getElementById("state");
const actions = document.getElementById("actions");
const alerts = document.getElementById("alerts");
function render() {
  actions.textContent = "";
  const t = transitions[state.textContent];
  if (!t) return;
  const b = document.createElement("button");
  b.textContent = t[0];
  b.onclick = () => {
    alerts.textContent = "";
    if (state.textContent === "Draft" && !document.getElementById("owner").value) {
      const a = document.createElement("span");
      a.setAttribute("role", "alert");
      a.textContent = "Owner is required";
      alerts.appendChild(a);
      return;
    }
    state.textContent = t[1];
    render();
  };
  actions.appendChild(b);
}
render();
document.getElementById("file").onchange = async (e) => {
  const f = e.target.files[0];
  await fetch("/upload/" + encodeURIComponent(f.name), { method: "POST", body: f });
  const li = document.createElement("li");
  li.textContent = f.name + " (" + f.size + " bytes)";
  document.getElementById("attachments").appendChild(li);
};
</script>
</body></html>
"#;

type Uploads = Arc<Mutex<HashMap<String, Vec<u8>>>>;

/// The record page and `POST /upload/:name`, which keeps each body in `uploads`.
fn app(uploads: Uploads) -> Router {
    Router::new()
        .get("/", |_| async {
            let mut res = http::Response::new(full(bytes::Bytes::from_static(PAGE.as_bytes())));
            res.headers_mut().insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("text/html; charset=utf-8"),
            );
            res
        })
        .post("/upload/:name", move |req| {
            let uploads = uploads.clone();
            let name = req.param("name").unwrap_or_default().to_string();
            async move {
                match req.read_body(1 << 20).await {
                    Ok(body) => {
                        uploads.lock().unwrap().insert(name, body.to_vec());
                        melt_http::text(StatusCode::OK, "stored")
                    }
                    Err(_) => melt_http::text(StatusCode::PAYLOAD_TOO_LARGE, "too large"),
                }
            }
        })
}

/// Serve the app on loopback. Returns its URL, a stop handle, and the upload store.
async fn serve() -> (String, oneshot::Sender<()>, Uploads) {
    let uploads: Uploads = Arc::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let server = Server::new(app(uploads.clone()));
    tokio::spawn(async move {
        server
            .serve(listener, async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    (format!("http://{addr}/"), stop, uploads)
}

/// Open the page in Chromium. Fails when no browser is installed.
fn open(url: &str) -> BrowserSession {
    let mut session = BrowserSession::open(url, &LaunchOptions::default())
        .unwrap_or_else(|e| panic!("open {url} in Chromium: {e}"));
    navigate_until_loaded(&mut session, url);
    session
}

/// Load the page, waiting on the load itself rather than on one tight reply.
///
/// `BrowserSession::navigate` gives the browser's first `Page.navigate` reply
/// five seconds (`wham/crates/cdp-runner/src/transport.rs`, `CdpClient::call`).
/// A freshly launched Chromium on a host shared with other CI runs can take
/// longer than that to answer, and the call then fails with "cdp response
/// timeout" although nothing is wrong. The page does load once the browser
/// catches up. This retries only that transport timeout, within a deadline
/// sized for a loaded host. Any other error, or the deadline, still fails the
/// test, and every step after it is unchanged.
fn navigate_until_loaded(session: &mut BrowserSession, url: &str) {
    let deadline = Instant::now() + LOAD_DEADLINE;
    loop {
        match session.navigate(url) {
            Ok(()) => return,
            Err(StepError::Cdp(msg))
                if msg.contains("cdp response timeout") && Instant::now() < deadline => {}
            Err(e) => panic!("the page loads: {e:?}"),
        }
    }
}

/// How long a loaded host may take to answer the first navigation.
const LOAD_DEADLINE: Duration = Duration::from_secs(90);

const WAIT: Duration = Duration::from_secs(10);

#[tokio::test(flavor = "multi_thread")]
async fn walks_a_record_through_four_lifecycle_states() {
    let (url, stop, _) = serve().await;
    tokio::task::spawn_blocking(move || {
        let mut s = open(&url);
        s.query("heading", "Record PO-1042").expect("the heading");
        s.query("status", "Draft").expect("starts as Draft");

        // Failure behaviour first: the policy refuses a submit without an owner.
        s.click_element("button", "Submit").expect("click Submit");
        s.wait_for("alert", "Owner is required", WAIT)
            .expect("the refusal is announced");
        s.query("status", "Draft").expect("still Draft");

        s.type_into("textbox", "Owner", "ops-a")
            .expect("type the owner");
        assert_eq!(s.query("textbox", "Owner").unwrap().value, "ops-a");

        for (button, state) in [
            ("Submit", "Submitted"),
            ("Approve", "Approved"),
            ("Close", "Closed"),
        ] {
            s.click_element("button", button)
                .unwrap_or_else(|e| panic!("click {button}: {e}"));
            s.wait_for("status", state, WAIT)
                .unwrap_or_else(|e| panic!("reach {state}: {e}"));
        }
        assert!(
            s.query("button", "Close").is_err(),
            "a closed record offers no transition"
        );

        let png = s.screenshot_png().expect("screenshot");
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n", "not a PNG");
        let width = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
        assert!(width > 0, "empty screenshot");
    })
    .await
    .unwrap();
    let _ = stop.send(());
}

#[tokio::test(flavor = "multi_thread")]
async fn uploads_a_file_through_the_native_picker() {
    let (url, stop, uploads) = serve().await;
    let contents: &[u8] = b"sku,qty\nA-100,12\n\xff\x00\x7f";
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("steps-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("receiving.csv");
    std::fs::write(&path, contents).unwrap();

    let file = path.clone();
    tokio::task::spawn_blocking(move || {
        let mut s = open(&url);
        // Chromium exposes <input type=file> as a button named by its label.
        s.upload_files("button", "Attachment", &[&file])
            .expect("DOM.setFileInputFiles");
        s.wait_for(
            "listitem",
            &format!("receiving.csv ({} bytes)", contents.len()),
            WAIT,
        )
        .expect("the page lists the attachment");
    })
    .await
    .unwrap();

    let got = uploads.lock().unwrap().get("receiving.csv").cloned();
    assert_eq!(got.as_deref(), Some(contents), "the server got the bytes");
    let _ = stop.send(());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Defeat run: a role and name the page does not have fails with an error that
/// names both and lists what the page exposes instead.
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_role_and_name_fails_with_a_clear_error() {
    let (url, stop, _) = serve().await;
    tokio::task::spawn_blocking(move || {
        let mut s = open(&url);
        // "Approve" exists only once the record is Submitted.
        let err = s
            .query("button", "Approve")
            .expect_err("Approve is not offered yet");
        let msg = err.to_string();
        assert!(msg.contains("role \"button\""), "{msg}");
        assert!(msg.contains("name \"Approve\""), "{msg}");
        assert!(msg.contains("button \"Submit\""), "{msg}");
        assert!(matches!(err, StepError::NotFound { .. }), "{err:?}");

        // Each acting step fails the same way.
        assert!(s.click_element("button", "Approve").is_err());
        assert!(s.type_into("textbox", "Approver", "x").is_err());
        assert!(matches!(
            s.upload_files("button", "Approve", &[Path::new("/nonexistent")]),
            Err(StepError::NotFound { .. })
        ));
        // And a present element that is not a file input is refused by name.
        let err = s
            .upload_files("textbox", "Owner", &[Path::new("/nonexistent")])
            .expect_err("a textbox takes no files");
        assert_eq!(
            err.to_string(),
            "textbox \"Owner\" is not an <input type=\"file\">"
        );
    })
    .await
    .unwrap();
    let _ = stop.send(());
}
