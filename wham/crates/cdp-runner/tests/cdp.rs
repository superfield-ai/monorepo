/// Helper: launch a browser session from `Config::default()` and return it.
/// If Chrome is not installed the test is skipped (returns `None`).
fn launch_or_skip() -> Option<cdp_runner::BrowserSession> {
    match cdp_runner::BrowserSession::launch(&cdp_runner::Config::default()) {
        Ok(session) => Some(session),
        Err(ref e) if e == "chrome binary not found" => {
            eprintln!("SKIP: no Chrome/Chromium binary found, skipping CDP integration test");
            None
        }
        Err(e) => {
            panic!("browser session launch failed: {}", e);
        }
    }
}

// ---------------------------------------------------------------------------
// Backwards-compatible monolithic test
// ---------------------------------------------------------------------------

#[test]
fn cdp_flow() {
    let result = cdp_runner::run(cdp_runner::Config::default());
    if let Err(ref e) = result {
        if e == "chrome binary not found" {
            eprintln!("SKIP: no Chrome/Chromium binary found, skipping CDP integration test");
            return;
        }
    }
    assert!(result.is_ok(), "cdp runner failed: {:?}", result.err());
}

// ---------------------------------------------------------------------------
// Atomic tests — each drives to a specific UI state independently.
// ---------------------------------------------------------------------------

#[test]
fn initial_load_renders_canvas() {
    let mut session = match launch_or_skip() {
        Some(s) => s,
        None => return,
    };
    session
        .setup_initial_load()
        .expect("failed to reach initial load state");
    let mut errs = Vec::new();
    session
        .take_screenshot("canvas_initial_load", &mut errs)
        .expect("screenshot failed");
    assert!(errs.is_empty(), "visual regression(s): {}", errs.join(", "));
}

#[test]
fn dynamic_validation_form_loads() {
    let mut session = match launch_or_skip() {
        Some(s) => s,
        None => return,
    };
    session
        .setup_dynamic_form()
        .expect("failed to reach dynamic validation form");
    let mut errs = Vec::new();
    session
        .take_screenshot("dynamic_form_loaded", &mut errs)
        .expect("screenshot failed");
    assert!(errs.is_empty(), "visual regression(s): {}", errs.join(", "));
}

#[test]
fn dynamic_validation_form_accepts_valid_input() {
    let mut session = match launch_or_skip() {
        Some(s) => s,
        None => return,
    };
    session
        .setup_filled_form()
        .expect("failed to reach filled form state");
    let mut errs = Vec::new();
    session
        .take_screenshot("valid_input_filled", &mut errs)
        .expect("screenshot failed");
    assert!(errs.is_empty(), "visual regression(s): {}", errs.join(", "));
}

#[test]
fn form_submit_shows_submitting_state() {
    let mut session = match launch_or_skip() {
        Some(s) => s,
        None => return,
    };
    session
        .setup_submitting_state()
        .expect("failed to reach submitting state");
    let mut errs = Vec::new();
    session
        .take_screenshot("submitting_state", &mut errs)
        .expect("screenshot failed");
    assert!(errs.is_empty(), "visual regression(s): {}", errs.join(", "));
}

#[test]
fn form_submit_success_shows_confirmation() {
    let mut session = match launch_or_skip() {
        Some(s) => s,
        None => return,
    };
    session
        .setup_success_state()
        .expect("failed to reach success state");
    let mut errs = Vec::new();
    session
        .take_screenshot("success_state", &mut errs)
        .expect("screenshot failed");
    assert!(errs.is_empty(), "visual regression(s): {}", errs.join(", "));
}

#[test]
fn form_submit_failure_shows_rollback_message() {
    let mut session = match launch_or_skip() {
        Some(s) => s,
        None => return,
    };
    session
        .setup_rollback_state()
        .expect("failed to reach rollback state");
    let mut errs = Vec::new();
    session
        .take_screenshot("rollback_state", &mut errs)
        .expect("screenshot failed");
    assert!(errs.is_empty(), "visual regression(s): {}", errs.join(", "));
}

// ---------------------------------------------------------------------------
// Scenario tests — navigate to ?scenario= URL, verify form renders.
// ---------------------------------------------------------------------------

#[test]
fn sign_in_form_loads() {
    let mut session = match launch_or_skip() {
        Some(s) => s,
        None => return,
    };
    session.navigate_to_scenario("sign-in");
    let mut errs = Vec::new();
    session
        .take_screenshot("sign_in_loaded", &mut errs)
        .expect("screenshot failed");
}

#[test]
fn checkout_form_loads() {
    let mut session = match launch_or_skip() {
        Some(s) => s,
        None => return,
    };
    session.navigate_to_scenario("checkout");
    let mut errs = Vec::new();
    session
        .take_screenshot("checkout_loaded", &mut errs)
        .expect("screenshot failed");
}

#[test]
fn notifications_form_loads() {
    let mut session = match launch_or_skip() {
        Some(s) => s,
        None => return,
    };
    session.navigate_to_scenario("notifications");
    let mut errs = Vec::new();
    session
        .take_screenshot("notifications_loaded", &mut errs)
        .expect("screenshot failed");
}

// ---------------------------------------------------------------------------
// File input — a file chosen in the hidden DOM input reaches the app.
// ---------------------------------------------------------------------------

#[test]
fn file_input_delivers_selected_file_to_app() {
    let pkg = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/web/pkg");
    if !pkg.join("ui_wasm.js").exists() {
        eprintln!("SKIP: examples/web/pkg is not built (wasm-bindgen output missing)");
        return;
    }
    let mut session = match launch_or_skip() {
        Some(s) => s,
        None => return,
    };

    let contents: &[u8] =
        b"sku,qty,received_at\nA-100,12,2026-10-13\nB-200,3,2026-10-13\n\xff\x00\x7f";
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    std::fs::create_dir_all(&dir).expect("create tmp dir");
    let path = dir.join("receiving-snapshot.csv");
    std::fs::write(&path, contents).expect("write csv");

    session.navigate_to_scenario("upload");
    session
        .choose_file("Receiving CSV", path.to_str().expect("utf8 path"))
        .expect("choose file");
    let json = session
        .wait_for_received_file(std::time::Duration::from_secs(5))
        .expect("file did not reach the app");

    let got: serde_json::Value = serde_json::from_str(&json).expect("json");
    assert_eq!(got["name"], "receiving-snapshot.csv");
    assert_eq!(got["type"], "text/csv");
    let bytes: Vec<u8> = got["bytes"]
        .as_array()
        .expect("bytes array")
        .iter()
        .map(|b| b.as_u64().expect("byte") as u8)
        .collect();
    assert_eq!(bytes, contents);
}
