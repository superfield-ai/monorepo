//! The live recording driver (`melt_test::live`, `melt fixtures record`) against a loopback server that echoes the
//! credential back in its body and in its response headers. No test here reaches a real endpoint.
//!
//! The server sends the credential back alone in an `authorization` response header. The scrubber does not know its
//! shape, so the header allowlist is what keeps it out of the fixture, and the driver's own scan is the second line.
//!
//! Defeat run, 12 November 2026: with `authorization` added to `HEADER_ALLOWLIST`, the echo test fails, as the driver
//! refuses the fixture ("repeats the credential"). With that change and the driver's own fixture scan both removed,
//! the fixture is written, and the `assert_absent` scan of the fixture file fails ("the password appears in the
//! fixture as plaintext").

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use melt_http::{full, Request, Response, Router, Server, StatusCode};
use melt_test::password::assert_absent;
use serde_json::{json, Value};
use tokio::net::TcpListener;

const CREDENTIAL: &str = "sk-live-Q9v3Xr7LmW2pT8nB";
const NOW: u64 = 1_800_000_000;

fn scratch(tag: &str) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = Path::new(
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
    .join(format!(
        "melt-test-live-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// How the loopback server answers.
#[derive(Clone, Copy)]
enum Echo {
    /// The `authorization` and `x-api-key` values in the body, under keys the scrubber knows, and in response headers.
    Headers,
    /// The bare credential under a key the scrubber does not know.
    Bare,
}

async fn answer(echo: Echo, req: Request) -> Response {
    let auth = req.header("authorization").unwrap_or("").to_string();
    let key = req.header("x-api-key").unwrap_or("").to_string();
    // The credential alone, with no `Bearer` before it, so only the allowlist keeps it out of the fixture's headers.
    let bare = key.clone() + auth.strip_prefix("Bearer ").unwrap_or(&auth);
    let body = match echo {
        Echo::Headers => json!({
            "echo": auth, "api_key": key, "type": "message",
            "usage": { "input_tokens": 12, "output_tokens": 3 },
        }),
        Echo::Bare => json!({ "text": bare }),
    };
    let mut res = Response::new(full(body.to_string()));
    *res.status_mut() = StatusCode::OK;
    let h = res.headers_mut();
    h.insert("content-type", "application/json".parse().unwrap());
    for (name, value) in [
        ("authorization", &bare),
        ("x-echo-api-key", &key),
        ("set-cookie", &auth),
    ] {
        if !value.is_empty() {
            h.insert(name, value.parse().unwrap());
        }
    }
    res
}

/// Serve on a loopback port from a thread of its own, so the driver's blocking `cli` can run on the test thread.
fn serve(echo: Echo) -> String {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            let router = Router::new()
                .post("/*rest", move |req| answer(echo, req))
                .get("/*rest", move |req| answer(echo, req));
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            tx.send(listener.local_addr().unwrap()).unwrap();
            let _ = Server::new(router)
                .drain_timeout(Duration::from_millis(100))
                .serve(listener, std::future::pending::<()>())
                .await;
        });
    });
    format!("http://{}", rx.recv().unwrap())
}

fn credential_file(dir: &Path) -> PathBuf {
    let path = dir.join("credential");
    std::fs::write(&path, format!("{CREDENTIAL}\n")).unwrap();
    path
}

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

fn files_in(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn an_echoed_credential_reaches_no_fixture_output_or_error_and_check_dir_accepts_the_fixture() {
    let base = serve(Echo::Headers);
    let work = scratch("echo");
    let cred = credential_file(&work);
    let fixtures = work.join("fixtures");
    for (name, placement) in [("bearer-call", None), ("api-key-call", Some("x-api-key"))] {
        let url = format!("{base}/v1/messages?trace=1");
        let mut list = vec![
            name,
            "--url",
            &url,
            "--method",
            "post",
            "--header",
            "content-type: application/json",
            "--header",
            "anthropic-version: 2023-06-01",
            "--credential-file",
            cred.to_str().unwrap(),
            "--dir",
            fixtures.to_str().unwrap(),
        ];
        if let Some(h) = placement {
            list.extend(["--credential-header", h]);
        }
        let out = melt_test::live::cli(&args(&list), NOW);
        let text = match &out {
            Ok(t) | Err(t) => t.clone(),
        };
        assert_absent("the driver's output or error", &text, CREDENTIAL);
        let text = out.unwrap_or_else(|e| panic!("{name} was not recorded: {e}"));
        assert!(
            text.contains(&format!("recorded {name} (status 200)")),
            "{text}"
        );

        let path = fixtures.join(format!("{name}.json"));
        let written = std::fs::read_to_string(&path).unwrap();
        assert_absent("the fixture", &written, CREDENTIAL);
        let v: Value = serde_json::from_str(&written).unwrap();
        // The credential did reach the server, so the scan above was not vacuous.
        let seen = format!("{}{}", v["body"]["echo"], v["body"]["api_key"]);
        assert!(seen.contains("[redacted]"), "{written}");
        assert_eq!(v["source"], json!(format!("{base}/v1/messages")));
        assert_eq!(
            v["body"]["usage"],
            json!({ "input_tokens": 12, "output_tokens": 3 })
        );
        let kept: Vec<&str> = v["headers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p[0].as_str().unwrap())
            .collect();
        assert!(
            kept.iter().all(|k| ["content-type", "date"].contains(k)),
            "{kept:?}"
        );
    }
    let problems = melt_test::check_dir(&fixtures, NOW, melt_test::fixtures::MAX_AGE_DAYS);
    assert!(problems.is_empty(), "{problems:?}");
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn a_reply_that_repeats_the_bare_credential_is_refused_and_writes_no_fixture() {
    let base = serve(Echo::Bare);
    let work = scratch("bare");
    let cred = credential_file(&work);
    let fixtures = work.join("fixtures");
    let url = format!("{base}/v1/models");
    let out = melt_test::live::cli(
        &args(&[
            "models",
            "--url",
            &url,
            "--credential-header",
            "x-api-key",
            "--credential-file",
            cred.to_str().unwrap(),
            "--dir",
            fixtures.to_str().unwrap(),
        ]),
        NOW,
    );
    let err = out.expect_err("a reply holding the credential is refused");
    assert_absent("the error", &err, CREDENTIAL);
    assert!(err.contains("repeats the credential"), "{err}");
    assert!(files_in(&fixtures).is_empty(), "{:?}", files_in(&fixtures));
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn a_missing_credential_file_is_refused_by_name_and_writes_no_fixture() {
    let base = serve(Echo::Headers);
    let work = scratch("missing");
    let fixtures = work.join("fixtures");
    let missing = work.join("no-such-credential");
    let url = format!("{base}/v1/messages");
    let err = melt_test::live::cli(
        &args(&[
            "call",
            "--url",
            &url,
            "--credential-file",
            missing.to_str().unwrap(),
            "--dir",
            fixtures.to_str().unwrap(),
        ]),
        NOW,
    )
    .expect_err("a missing credential file is refused");
    assert!(err.contains(missing.to_str().unwrap()), "{err}");
    assert!(err.contains("cannot be read"), "{err}");
    assert!(!fixtures.exists() || files_in(&fixtures).is_empty());
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn a_credential_on_the_command_line_or_in_the_url_is_refused_without_echoing_it() {
    let work = scratch("argv");
    let cred = credential_file(&work);
    let c = cred.to_str().unwrap();
    for list in [
        vec![
            "call",
            "--url",
            "http://127.0.0.1:9/x",
            "--credential-file",
            c,
            "--header",
            &format!("x-api-key: {CREDENTIAL}"),
        ],
        vec![
            "call",
            "--url",
            "http://127.0.0.1:9/x",
            "--credential-file",
            c,
            "--header",
            &format!("Authorization: Bearer {CREDENTIAL}"),
        ],
        vec![
            "call",
            "--url",
            "http://127.0.0.1:9/x",
            "--credential-file",
            c,
            "--token",
            CREDENTIAL,
        ],
        vec![
            "call",
            CREDENTIAL,
            "--url",
            "http://127.0.0.1:9/x",
            "--credential-file",
            c,
        ],
        vec![
            "call",
            "--url",
            "http://127.0.0.1:9/x",
            "--credential-file",
            c,
            "--header",
            &format!("Cookie: s={CREDENTIAL}"),
        ],
    ] {
        let err = melt_test::live::cli(&args(&list), NOW).expect_err("refused");
        assert_absent("the error", &err, CREDENTIAL);
    }
    let in_url = format!("http://user:{CREDENTIAL}@127.0.0.1:9/x");
    let err = melt_test::live::cli(
        &args(&["call", "--url", &in_url, "--credential-file", c]),
        NOW,
    )
    .expect_err("a URL with user credentials is refused");
    assert_absent("the error", &err, CREDENTIAL);
    assert!(err.contains("user credentials"), "{err}");
    let err = melt_test::live::cli(
        &args(&[
            "call",
            "--url",
            "https://example.invalid/x",
            "--credential-file",
            c,
        ]),
        NOW,
    )
    .expect_err("https without trust is refused before any call");
    assert!(err.contains("--trust"), "{err}");
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn a_transport_error_holds_no_credential() {
    let work = scratch("transport");
    let cred = credential_file(&work);
    // A closed loopback port: the call fails at connect, after the credential is read.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let url = format!("http://127.0.0.1:{port}/v1/messages");
    let err = melt_test::live::cli(
        &args(&[
            "call",
            "--url",
            &url,
            "--credential-file",
            cred.to_str().unwrap(),
            "--timeout",
            "5",
            "--dir",
            work.join("fixtures").to_str().unwrap(),
        ]),
        NOW,
    )
    .expect_err("nothing listens");
    assert_absent("the error", &err, CREDENTIAL);
    assert!(files_in(&work.join("fixtures")).is_empty());
    let _ = std::fs::remove_dir_all(&work);
}
