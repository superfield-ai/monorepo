//! `consumer-first-gate-gaps`: the run ledger records the config file each
//! hash came from, an old ledger line still reads back, and the push
//! credential precheck covers an http(s) remote.

use crate::config::PushConfig;
use crate::gate::{resolve_gate, GateContext};
use crate::policy::PolicyEntry;
use forge_core::bound::wire::{GateRequest, GateResponse};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "flowd-gate-gap-{}-{}-{name}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn request(args: serde_json::Value, repo: &Path) -> GateRequest {
    GateRequest {
        protocol: 1,
        kind: "gate".to_string(),
        command: "merge-feature".to_string(),
        project: "ctl".to_string(),
        feature_id: "f1".to_string(),
        repo: repo.display().to_string(),
        args,
        session_token: None,
        admitted_session_id: None,
    }
}

fn policy() -> Vec<PolicyEntry> {
    vec![PolicyEntry {
        uid: 1000,
        project: "*".to_string(),
        commands: vec!["merge-feature".to_string()],
        expires_at: None,
        features: vec!["*".to_string()],
    }]
}

/// The hash flowd computes for a trunk with no `.forgectl.yaml`.
fn default_hash() -> String {
    forge_core::config::ci_cost_workflow_hash_of(None).unwrap()
}

/// A scratch trunk at `dir`: one commit, no `.forgectl.yaml`.
fn init_trunk(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "user.email", "t@t.t"]);
    git(dir, &["config", "user.name", "t"]);
    git(dir, &["commit", "-q", "--allow-empty", "-m", "init"]);
}

/// `merge-feature` arguments that agree with the trunk at `trunk`.
fn merge_args(trunk: &Path) -> serde_json::Value {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(trunk)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    serde_json::json!({
        "head_sha": "deadbeef",
        "branch": "feature/f1",
        "workflow_hash": default_hash(),
        "workflow_source": "/repo/.forgectl.yaml",
        "expected_trunk_sha": String::from_utf8_lossy(&out.stdout).trim(),
        "trunk": "main",
    })
}

fn refusal(response: GateResponse) -> String {
    match response {
        GateResponse::Refused { reason, .. } => reason,
        other => panic!("expected Refused, got {other:?}"),
    }
}

fn run_request(source: &str) -> forge_core::bound::wire::RunStepRequest {
    serde_json::from_value(serde_json::json!({
        "protocol": 1, "kind": "run_step", "step_id": "ci", "capabilities": [],
        "sandbox": null, "commands": [], "workdir": "/tmp", "env": [],
        "run_id": "r", "project": "ctl", "sha": "deadbeef", "workflow_hash": "h1",
        "workflow_source": source,
    }))
    .unwrap()
}

/// The server's ledger write copies the request's `workflow_source` onto the
/// line, and a request without one writes no such key at all.
#[test]
fn the_run_ledger_line_carries_the_workflow_source_of_the_request() {
    let line = crate::server::run_ledger_line(
        &run_request("/wt/.forgectl.yaml"),
        1000,
        Some(0),
        1,
        false,
        Default::default(),
    );
    let json = serde_json::to_value(&line).unwrap();
    assert_eq!(json["workflow_source"], "/wt/.forgectl.yaml");

    let bare = crate::server::run_ledger_line(
        &run_request(""),
        1000,
        Some(0),
        1,
        false,
        Default::default(),
    );
    let json = serde_json::to_value(&bare).unwrap();
    assert!(json.get("workflow_source").is_none(), "{json}");
}

/// An older client's request, with no `workflow_source` key, still parses.
#[test]
fn an_old_run_step_request_without_workflow_source_still_parses() {
    let req: forge_core::bound::wire::RunStepRequest = serde_json::from_value(serde_json::json!({
        "protocol": 1, "kind": "run_step", "step_id": "ci", "capabilities": [],
        "sandbox": null, "commands": [], "workdir": "/tmp", "env": [], "run_id": "r",
    }))
    .unwrap();
    assert_eq!(req.workflow_source, "");
}

/// A ledger line from an older flowd (no `workflow_source` key) is read back
/// and the refusal says the source was not recorded, never inventing a path.
#[test]
fn an_old_ledger_line_without_workflow_source_says_the_source_was_not_recorded() {
    let log_root = scratch("old-ledger");
    let trunk = log_root.join("trunk");
    init_trunk(&trunk);
    std::fs::write(
        log_root.join("runs.jsonl"),
        "{\"ts\":\"1\",\"run_id\":\"r\",\"uid\":1000,\"project\":\"ctl\",\"sha\":\"deadbeef\",\
         \"workflow_hash\":\"oldhash\",\"step_id\":\"ci\",\"exit_code\":0,\"duration_ms\":1,\
         \"secrets\":[],\"network\":false}\n",
    )
    .unwrap();
    let ctx = GateContext {
        policy: policy(),
        ..Default::default()
    };
    let reason = refusal(resolve_gate(
        request(merge_args(&trunk), &trunk),
        &ctx,
        &log_root,
        1000,
        1,
        0,
    ));
    assert!(reason.contains("oldhash"), "{reason}");
    assert!(reason.contains("source not recorded"), "{reason}");
    assert!(
        !reason.contains("oldhash (computed from"),
        "no path may be invented: {reason}"
    );
    std::fs::remove_dir_all(&log_root).ok();
}

/// A line written by the current flowd round-trips its source into the
/// refusal, next to its own hash.
#[test]
fn a_written_ledger_line_names_its_config_file_in_the_refusal() {
    let log_root = scratch("new-ledger");
    let trunk = log_root.join("trunk");
    init_trunk(&trunk);
    let line = crate::server::run_ledger_line(
        &run_request("/wt/.forgectl.yaml"),
        1000,
        Some(0),
        1,
        false,
        Default::default(),
    );
    crate::ledger::append(&log_root, &line).unwrap();
    let ctx = GateContext {
        policy: policy(),
        ..Default::default()
    };
    let reason = refusal(resolve_gate(
        request(merge_args(&trunk), &trunk),
        &ctx,
        &log_root,
        1000,
        1,
        0,
    ));
    assert!(
        reason.contains("h1 (computed from /wt/.forgectl.yaml)"),
        "{reason}"
    );
    std::fs::remove_dir_all(&log_root).ok();
}

/// A tiny http server: every request gets `status`; counts requests.
fn stub_http(status: &'static str) -> (String, Arc<AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://127.0.0.1:{}/o/r.git",
        listener.local_addr().unwrap().port()
    );
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            counter.fetch_add(1, Ordering::SeqCst);
            // One thread per connection, and read the whole request head
            // before answering: closing with unread bytes would reset the
            // connection and turn an authentication failure into a network
            // error on a slow host.
            std::thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
                let mut head = Vec::new();
                let mut buf = [0u8; 4096];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let reply = format!(
                    "HTTP/1.1 {status}\r\nWWW-Authenticate: Basic realm=\"stub\"\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Write);
                // Drain until the client closes so no reset reaches it.
                while matches!(stream.read(&mut buf), Ok(n) if n > 0) {}
            });
        }
    });
    (url, hits)
}

/// A caller repo with one commit and an `arbiter` remote at `url`, plus a
/// passing ledger line so the credential precheck is the next gate.
fn push_setup(name: &str, url: &str) -> (PathBuf, PathBuf, GateContext) {
    let log_root = scratch(name);
    let caller = log_root.join("caller");
    init_trunk(&caller);
    git(&caller, &["remote", "add", "arbiter", url]);
    let mut line = crate::server::run_ledger_line(
        &run_request("/repo/.forgectl.yaml"),
        1000,
        Some(0),
        1,
        false,
        Default::default(),
    );
    line.workflow_hash = default_hash();
    crate::ledger::append(&log_root, &line).unwrap();
    let ctx = GateContext {
        policy: policy(),
        push: Some(PushConfig {
            remote: "arbiter".to_string(),
            key: PathBuf::from("/nonexistent/push-key"),
            git_identity: "flowd <flowd@test-node>".to_string(),
        }),
        repos_root: log_root.join("repos"),
        ..GateContext::default()
    };
    (log_root, caller, ctx)
}

/// An https-style remote whose server rejects the credential no longer
/// refuses: the gate answers a one-line pending note naming the remote and the
/// cause, before the private clone is touched.
#[test]
fn an_http_remote_that_rejects_authentication_lands_pending() {
    let (url, hits) = stub_http("401 Unauthorized");
    let (log_root, caller, ctx) = push_setup("http-401", &url);
    let probed = crate::push_probe::probe_http_push(&caller, &url);
    assert!(
        probed.is_err(),
        "the probe did not see an authentication failure ({probed:?}, {} hits)",
        hits.load(Ordering::SeqCst)
    );
    let output = match resolve_gate(
        request(merge_args(&caller), &caller),
        &ctx,
        &log_root,
        1000,
        1,
        0,
    ) {
        GateResponse::Done { output } => output,
        other => panic!("expected Done, got {other:?}"),
    };
    assert!(
        hits.load(Ordering::SeqCst) > 0,
        "the remote was never probed"
    );
    assert!(output.starts_with("push pending"), "{output}");
    assert!(output.contains("push credential"), "{output}");
    assert!(output.contains("'arbiter'"), "{output}");
    // The cause is git's own wording and varies by version; the product
    // guarantees only that a cause is given on one line.
    assert!(output.contains("was refused ("), "{output}");
    assert_eq!(output.lines().count(), 1, "{output}");
    assert!(
        !ctx.repos_root.exists(),
        "no private clone may be made when the push is skipped"
    );
    std::fs::remove_dir_all(&log_root).ok();
}

/// A remote that is reachable but fails for a non-authentication reason is
/// not refused by the credential check: the real push reports it itself.
#[test]
fn an_http_remote_failing_for_a_non_auth_reason_is_not_refused_as_a_credential() {
    let (url, hits) = stub_http("200 OK");
    let (log_root, caller, ctx) = push_setup("http-200", &url);
    let response = resolve_gate(
        request(merge_args(&caller), &caller),
        &ctx,
        &log_root,
        1000,
        1,
        0,
    );
    assert!(
        hits.load(Ordering::SeqCst) > 0,
        "the remote was never probed"
    );
    assert!(
        !format!("{response:?}").contains("push credential"),
        "{response:?}"
    );
    std::fs::remove_dir_all(&log_root).ok();
}

/// A local path or `file://` remote is never probed, and the gate does not
/// refuse it as a credential problem.
#[test]
fn a_file_or_path_remote_is_never_probed() {
    for url in [
        "file:///nonexistent/o/r.git",
        "/nonexistent/o/r.git",
        "../r.git",
    ] {
        assert!(!crate::push_probe::is_http_remote(url), "{url}");
    }
    assert!(crate::push_probe::is_http_remote(
        "https://example.invalid/o/r.git"
    ));

    let bare_holder = scratch("file-remote");
    let bare = bare_holder.join("arbiter.git");
    git(&bare_holder, &["init", "-q", "--bare", "arbiter.git"]);
    let (log_root, caller, ctx) =
        push_setup("file-remote-gate", &format!("file://{}", bare.display()));
    let response = resolve_gate(
        request(merge_args(&caller), &caller),
        &ctx,
        &log_root,
        1000,
        1,
        0,
    );
    assert!(
        !format!("{response:?}").contains("push credential"),
        "{response:?}"
    );
    std::fs::remove_dir_all(&log_root).ok();
    std::fs::remove_dir_all(&bare_holder).ok();
}

/// The exact stderr lines git 2.47.3 (the CI image) and 2.43 (a host) print
/// when the server answers 401 and the credential prompt is refused.
#[test]
fn git_authentication_failures_are_classified_across_versions() {
    for line in [
        "fatal: unable to get password from user",
        "fatal: Authentication failed for 'http://127.0.0.1:1/o/r.git/'",
        "fatal: could not read Username for 'http://h': terminal prompts disabled",
        "fatal: could not read Username for 'http://h': No such device or address",
        "remote: HTTP 403",
        "error: The requested URL returned error: 401",
    ] {
        assert!(crate::push_probe::is_auth_failure(line), "{line}");
    }
    for line in [
        "fatal: unable to access 'http://h/': Could not resolve host: h",
        "fatal: unable to access 'http://h/': Failed to connect to h port 80",
        "! [rejected] HEAD -> x (non-fast-forward)",
        "fatal: unable to access 'http://h/': Recv failure: Connection reset by peer",
    ] {
        assert!(!crate::push_probe::is_auth_failure(line), "{line}");
    }
}
