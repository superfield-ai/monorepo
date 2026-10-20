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
// Transport test — a real Chromium, with no app page needed.
// ---------------------------------------------------------------------------

/// Launch Chromium and capture a screenshot of its blank page. This runs the
/// bought transport end to end: `ureq` reads /json/list, `tungstenite` opens the
/// CDP socket, and `base64` decodes the PNG that Chromium sends.
#[test]
fn chromium_session_captures_a_blank_page() {
    let dir = std::env::temp_dir().join(format!("cdp-transport-{}", std::process::id()));
    let config = cdp_runner::Config {
        start_server: false,
        screenshot_dir: Some(dir.clone()),
        ..cdp_runner::Config::default()
    };
    let mut session = match cdp_runner::BrowserSession::launch(&config) {
        Ok(session) => session,
        Err(ref e) if e == "chrome binary not found" => {
            eprintln!("SKIP: no Chrome/Chromium binary found, skipping CDP transport test");
            return;
        }
        Err(e) => panic!("browser session launch failed: {}", e),
    };
    let mut errs = Vec::new();
    session
        .take_screenshot("cdp_transport_blank_page", &mut errs)
        .expect("screenshot failed");
    let png = std::fs::read(dir.join("cdp_transport_blank_page.png")).expect("no screenshot file");
    let _ = std::fs::remove_dir_all(&dir);
    let image = image::load_from_memory(&png).expect("the screenshot is not a PNG");
    assert!(image.width() > 0 && image.height() > 0, "empty screenshot");
}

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

// ---------------------------------------------------------------------------
// Accessibility roles — Chromium's accessibility tree exposes the DOM mirror
// of the table, list, banner, status, link and tab views.
// ---------------------------------------------------------------------------

/// A node that Chromium exposes (not ignored) with this role and name.
fn find_ax<'a>(
    nodes: &'a [cdp_runner::AxNode],
    role: &str,
    name: &str,
) -> Option<&'a cdp_runner::AxNode> {
    nodes
        .iter()
        .find(|n| !n.ignored && n.role == role && n.name == name)
}

#[test]
fn chromium_ax_tree_exposes_each_view_role() {
    let pkg = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/web/pkg");
    if !pkg.join("ui_wasm.js").exists() {
        eprintln!("SKIP: examples/web/pkg is not built (wasm-bindgen output missing)");
        return;
    }
    let mut session = match launch_or_skip() {
        Some(s) => s,
        None => return,
    };
    session.navigate_to_scenario("roles");
    let nodes = session.accessibility_tree().expect("AX tree");

    // Every role, by Chromium role and accessible name.
    let expected = [
        ("region", "Case PO-1042-1"),
        ("banner", "Case is awaiting evidence"),
        ("alert", "Upload failed"),
        ("status", "Cleared"),
        ("link", "Open case"),
        ("tablist", "Case sections"),
        ("tab", "Overview"),
        ("tab", "History"),
        ("list", "Details"),
        ("listitem", "Owner"),
        ("list", "Timeline"),
        ("listitem", "Opened"),
        ("list", "List"),
        ("listitem", "PO-1042-1"),
        ("listitem", "R-5501"),
        ("table", "Exception queue"),
        ("columnheader", "Reference"),
        ("row", "PO-1000-1, ops-a, 0 days"),
        ("cell", "PO-1000-1"),
        ("textbox", "Evaluation date (YYYY-MM-DD)"),
    ];
    let missing: Vec<String> = expected
        .iter()
        .filter(|(role, name)| find_ax(&nodes, role, name).is_none())
        .map(|(role, name)| format!("{role} \"{name}\""))
        .collect();
    assert!(
        missing.is_empty(),
        "roles missing from the Chromium AX tree: {}\nrole/name pairs present: {:?}",
        missing.join(", "),
        nodes
            .iter()
            .filter(|n| !n.ignored)
            .map(|n| format!("{} \"{}\"", n.role, n.name))
            .collect::<Vec<_>>()
    );

    // Nesting: cell in row in table, columnheader in the header row.
    let parent = |n: &cdp_runner::AxNode| -> Option<&cdp_runner::AxNode> {
        let mut id = n.parent_id.as_deref();
        while let Some(pid) = id {
            let p = nodes.iter().find(|x| x.node_id == pid)?;
            if !p.ignored && p.role != "generic" && p.role != "none" {
                return Some(p);
            }
            id = p.parent_id.as_deref();
        }
        None
    };
    let cell = find_ax(&nodes, "cell", "PO-1000-1").unwrap();
    let row = parent(cell).expect("cell has a parent");
    assert_eq!(row.role, "row");
    assert_eq!(parent(row).map(|t| t.role.as_str()), Some("table"));
    let head = find_ax(&nodes, "columnheader", "Reference").unwrap();
    assert_eq!(parent(head).map(|r| r.role.as_str()), Some("row"));
    let tab = find_ax(&nodes, "tab", "History").unwrap();
    assert_eq!(parent(tab).map(|r| r.role.as_str()), Some("tablist"));
    let item = find_ax(&nodes, "listitem", "Owner").unwrap();
    assert_eq!(parent(item).map(|r| r.role.as_str()), Some("list"));

    // The tab strip reports which tab is selected.
    assert_eq!(
        find_ax(&nodes, "tab", "Overview")
            .unwrap()
            .property("selected"),
        Some("true")
    );
    assert_ne!(tab.property("selected"), Some("true"));

    // Attributes Chromium's tree has no property for are read from the mirror.
    let attr = |session: &mut cdp_runner::BrowserSession, sel: &str, name: &str| {
        session
            .eval(&format!(
                "(function(){{const e=document.querySelector('{sel}'); return e ? (e.getAttribute('{name}')||'') : 'no element';}})()"
            ))
            .expect("eval")
    };
    assert_eq!(attr(&mut session, "[role=table]", "aria-rowcount"), "1001");
    assert_eq!(
        attr(&mut session, "[role=columnheader]", "aria-sort"),
        "none"
    );
    assert_eq!(attr(&mut session, "[role=row]", "aria-rowindex"), "1");
    assert_eq!(
        attr(
            &mut session,
            "[role=tab][aria-label=History]",
            "aria-selected"
        ),
        "false"
    );
    assert_eq!(
        attr(
            &mut session,
            "[role=tab][aria-label=Overview]",
            "aria-selected"
        ),
        "true"
    );
    // The date field is a named textbox that holds the ISO date and states the format.
    let date_sel = r#"[role=textbox][aria-label="Evaluation date (YYYY-MM-DD)"]"#;
    assert_eq!(attr(&mut session, date_sel, "placeholder"), "YYYY-MM-DD");
    let date_value = session
        .eval(&format!("document.querySelector('{date_sel}').value"))
        .expect("eval");
    assert_eq!(date_value, "2026-10-13");

    // Virtualized: far fewer mirrored rows than the 1,001 in the table.
    let rows: usize = session
        .eval("String(document.querySelectorAll('[role=table] [role=row]').length)")
        .expect("eval")
        .parse()
        .expect("count");
    assert!(rows > 2 && rows < 40, "mirrored rows: {rows}");
}

// ---------------------------------------------------------------------------
// Banner wrap — a 150-character message is mirrored in full, never clipped.
// ---------------------------------------------------------------------------

#[test]
fn chromium_banner_mirror_text_is_the_full_message() {
    let pkg = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/web/pkg");
    if !pkg.join("ui_wasm.js").exists() {
        eprintln!("SKIP: examples/web/pkg is not built (wasm-bindgen output missing)");
        return;
    }
    let mut session = match launch_or_skip() {
        Some(s) => s,
        None => return,
    };
    session.navigate_to_scenario("banner");
    let nodes = session.accessibility_tree().expect("AX tree");
    let message = "Simulated role: demo only. Actor attribution does not claim authenticated identity or production access control. Nothing here is a login or any grant.";
    assert_eq!(message.chars().count(), 150);
    let banner = find_ax(&nodes, "banner", message);
    assert!(
        banner.is_some(),
        "banner with the full message missing; present: {:?}",
        nodes
            .iter()
            .filter(|n| !n.ignored)
            .map(|n| format!("{} \"{}\"", n.role, n.name))
            .collect::<Vec<_>>()
    );
    let text = session
        .eval("(function(){const e=document.querySelector('[role=banner]'); return e ? (e.getAttribute('aria-label')||e.textContent||'') : 'no element';})()")
        .expect("eval");
    assert_eq!(text, message);
}
