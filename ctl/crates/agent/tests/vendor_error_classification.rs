//! What a failed claude run is called, and what the run log says about it.
//!
//! Every case here runs the real [`forge_agent::invoke`] against a stub
//! binary that prints a captured Claude Code envelope (`tests/fixtures/`) and
//! exits as claude did, then classifies the error text `invoke` produced.
//! That is the whole path the unattended loop takes, and the path that
//! misnamed a sandbox with no egress as cost-exhausted on 22 October 2026.
//!
//! The fixtures and their provenance are listed in `tests/fixtures/README.md`.

use forge_agent::breaker::{classify_error, FailureClass, API_NEVER_REACHED};
use forge_agent::InvokeOptions;
use forge_core::{PromptDelivery, RegisteredVendor, VendorOutput};
use std::path::{Path, PathBuf};

static FIXTURE_DIR: std::sync::LazyLock<&str> = std::sync::LazyLock::new(|| {
    &*format!(
        "{}{}",
        std::env::var("CARGO_MANIFEST_DIR").unwrap(),
        "/tests/fixtures"
    )
    .leak()
});

/// The classes that accuse the vendor's account or the provider. Reaching one
/// of these parks work and opens the breaker for as long as the policy's cap,
/// so a reply that does not prove one must never land here.
const VENDOR_FAULTS: &[FailureClass] = &[
    FailureClass::CostExhausted,
    FailureClass::RateLimit,
    FailureClass::Outage,
];

struct Case {
    fixture: &'static str,
    expect: FailureClass,
    /// Fragments of the vendor's own message the run log must carry.
    detail_contains: &'static [&'static str],
}

#[test]
fn captured_claude_error_replies_are_classified_by_what_claude_said() {
    let cases = [
        // The 22 October 2026 incident. `402f` in the session id was read as
        // an HTTP 402; `duration_api_ms` 0 says the request never left the
        // machine, so no account fact can be read out of this reply at all.
        Case {
            fixture: "claude-session-id-402.json",
            expect: FailureClass::Transport,
            detail_contains: &[API_NEVER_REACHED, "API Error: Connection error."],
        },
        // A second no-egress reply, whose duration, turn count and token
        // count are 429, 503 and 402. Those stand alone inside the envelope
        // (`"input_tokens": 402,`), so token matching cannot save this one —
        // only reporting claude's own message instead of the blob can.
        Case {
            fixture: "claude-no-network.json",
            expect: FailureClass::Transport,
            detail_contains: &[API_NEVER_REACHED, "API Error: fetch failed"],
        },
        Case {
            fixture: "claude-rate-limit-429.json",
            expect: FailureClass::RateLimit,
            detail_contains: &["rate_limit_error", "exceed your organization's rate limit"],
        },
        Case {
            fixture: "claude-credit-balance-402.json",
            expect: FailureClass::CostExhausted,
            detail_contains: &["credit balance is too low", "invalid_request_error"],
        },
    ];

    for case in cases {
        let raw = fixture(case.fixture);
        let detail = invoke_failing_stub(case.fixture, &raw, 1);
        let class = classify_error(&detail);
        assert_eq!(
            class,
            case.expect,
            "{}: classified {} from {detail:?}",
            case.fixture,
            class.as_str()
        );
        for fragment in case.detail_contains {
            assert!(
                detail.contains(fragment),
                "{}: the run log must carry {fragment:?}, got {detail:?}",
                case.fixture
            );
        }
        // The defeat check, in two halves, because the defect had two.
        //
        // Half one, narrowing: the error text is claude's own message, so no
        // id and no token count stands in front of the classifier at all.
        // Report the envelope again — the 500-character blob cut — and this
        // fails, and `claude-no-network.json`'s `"input_tokens": 402` turns a
        // sandbox with no egress back into cost-exhausted.
        let session_id = session_id(&raw);
        assert!(
            !detail.contains(&session_id),
            "{}: the envelope's session id reached the error text: {detail:?}",
            case.fixture
        );
        // Half two, token matching: an id is never a status code, wherever it
        // is read. Restore bare-substring matching and the incident's
        // `2883555c-4a9f-402f-…` is a 402 again.
        let id_class = classify_error(&session_id);
        assert!(
            !VENDOR_FAULTS.contains(&id_class),
            "{}: the session id {session_id} alone classified {} — a status \
             code was matched inside an id",
            case.fixture,
            id_class.as_str()
        );
    }
}

/// The same reply delivered the way claude usually delivers it: exit 0 with
/// `is_error` set. The in-band path reported the raw blob too, so it has to
/// narrow the same way.
#[test]
fn an_in_band_error_reply_reports_the_vendors_own_message() {
    let raw = fixture("claude-session-id-402.json");
    let detail = invoke_failing_stub("in-band", &raw, 0);
    assert!(
        detail.contains("is_error"),
        "the in-band path names the field it tripped on: {detail:?}"
    );
    assert!(detail.contains(API_NEVER_REACHED), "{detail:?}");
    assert!(
        detail.contains("API Error: Connection error."),
        "{detail:?}"
    );
    assert_eq!(classify_error(&detail), FailureClass::Transport);
}

/// A sandbox that broke the run is ours to fix, not the vendor's: when the
/// wrapper complains on stderr, that complaint reaches the log and outranks
/// the reply's own words. This is the cause the 22 October incident actually
/// had — a sandbox launched with no egress proxy.
#[test]
fn a_broken_sandbox_behind_the_reply_is_an_engineering_failure() {
    let raw = fixture("claude-session-id-402.json");
    let detail = invoke_failing_stub_with_stderr(
        "sandbox",
        &raw,
        "bwrap: Can't bind mount /run/egress-proxy: Permission denied",
    );
    assert!(
        detail.contains("egress-proxy"),
        "the wrapper's complaint reaches the log: {detail:?}"
    );
    assert!(
        detail.contains("API Error: Connection error."),
        "{detail:?}"
    );
    assert_eq!(classify_error(&detail), FailureClass::Engineering);
}

/// A reply that is not JSON at all keeps the old behaviour: there is no
/// vendor message to prefer, so the pipes are all there is.
#[test]
fn a_vendor_that_wrote_no_envelope_still_reports_its_output() {
    let detail = invoke_failing_stub("plain", "claude: command failed\n", 1);
    assert!(detail.contains("claude: command failed"), "{detail:?}");
}

/// The `session_id` a fixture carries. It is the field that caused the
/// incident, so both defeat halves are stated against it.
fn session_id(raw: &str) -> String {
    let value: serde_json::Value = serde_json::from_str(raw).expect("a fixture is a JSON object");
    value["session_id"]
        .as_str()
        .expect("every fixture carries a session id")
        .to_string()
}

fn fixture(name: &str) -> String {
    let path = Path::new(*FIXTURE_DIR).join(name);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("fixture {} is unreadable: {e}", path.display()))
}

/// Run a stub `claude` that prints `stdout` and exits `code`, and return the
/// error text `invoke` reported.
fn invoke_failing_stub(label: &str, stdout: &str, code: i32) -> String {
    invoke_stub(label, stdout, "", code)
}

fn invoke_failing_stub_with_stderr(label: &str, stdout: &str, stderr: &str) -> String {
    invoke_stub(label, stdout, stderr, 1)
}

fn invoke_stub(label: &str, stdout: &str, stderr: &str, code: i32) -> String {
    let scratch = Scratch::new(label);
    let reply = scratch.dir.join("reply.json");
    std::fs::write(&reply, stdout).unwrap();
    let bin = scratch.dir.join("claude");
    let mut script = format!("#!/bin/sh\ncat '{}'\n", reply.display());
    if !stderr.is_empty() {
        let complaint = scratch.dir.join("complaint.txt");
        std::fs::write(&complaint, stderr).unwrap();
        script.push_str(&format!("cat '{}' >&2\n", complaint.display()));
    }
    script.push_str(&format!("exit {code}\n"));
    std::fs::write(&bin, script).unwrap();
    make_executable(&bin);
    let vendor = claude_vendor(&bin);
    forge_agent::invoke(&vendor, "do the thing", &InvokeOptions::default())
        .expect_err("the stub reports a failed run")
}

/// The claude preset as `vendor register` writes it: a JSON envelope whose
/// reply is `result` and whose failure flag is `is_error`.
fn claude_vendor(binary: &Path) -> RegisteredVendor {
    RegisteredVendor {
        id: "claude".to_string(),
        binary: binary.to_string_lossy().into_owned(),
        args: ["-p", "--output-format", "json"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        prompt_delivery: PromptDelivery::Stdin,
        output: VendorOutput::JsonField("result".to_string()),
        error_field: Some("is_error".to_string()),
        usage_tokens_field: None,
        usage_cost_field: Some("total_cost_usd".to_string()),
        harness: None,
        login: None,
        resume_flag: None,
        created_at: 0,
        updated_at: 0,
    }
}

fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A temp directory for one case, removed when the case ends.
struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "forge-agent-vendor-error-{}-{label}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch { dir }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
