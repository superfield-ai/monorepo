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
// Interaction machinery — the `workspace` scenario drives the overlay layer,
// the focus trap, drag and drop that waits for the server, and the keyboard
// move. The mock server confirms a move 900 ms after it is requested.
// ---------------------------------------------------------------------------

use std::time::Duration;

const TASKS: &str = "Task list";

fn open_workspace() -> Option<cdp_runner::BrowserSession> {
    let mut session = launch_or_skip()?;
    session.navigate_to_scenario("workspace");
    session
        .wait_for_text("Draft brief", Duration::from_secs(5))
        .expect("workspace scenario did not render");
    Some(session)
}

#[test]
fn focus_trap_keeps_tab_inside_the_dialog_and_escape_returns_focus() {
    let mut s = match open_workspace() {
        Some(s) => s,
        None => return,
    };
    assert!(
        !s.has_text("Confirm the change?").unwrap(),
        "no dialog before the click"
    );
    s.click("Open dialog").unwrap();
    s.wait_for_text("Confirm the change?", Duration::from_secs(2))
        .expect("the dialog opened");
    assert_eq!(
        s.children_of("Confirm dialog").unwrap(),
        vec!["Confirm the change?", "Note", "Cancel", "Confirm"],
        "the dialog node holds the dialog's widgets"
    );
    assert_eq!(
        s.focused_name().unwrap(),
        "Note",
        "focus moved into the dialog"
    );
    let mut seen = Vec::new();
    for _ in 0..6 {
        s.press_key("Tab").unwrap();
        seen.push(s.focused_name().unwrap());
    }
    assert_eq!(
        seen,
        vec!["Cancel", "Confirm", "Note", "Cancel", "Confirm", "Note"],
        "Tab cycles through the dialog's widgets only"
    );
    s.press_key_with("Tab", true).unwrap();
    assert_eq!(s.focused_name().unwrap(), "Confirm", "Shift+Tab goes back");
    // A click on a page button under the scrim neither reaches it nor keeps the dialog open.
    let (x, y) = s.center_of("Alpha").unwrap();
    s.pointer_down(x, y).unwrap();
    s.pointer_up(x, y).unwrap();
    s.tick().unwrap();
    assert!(
        !s.has_text("Opened Alpha").unwrap(),
        "the scrim took the click"
    );
    assert!(
        !s.has_text("Confirm the change?").unwrap(),
        "a press on the scrim dismissed"
    );
    assert_eq!(
        s.focused_name().unwrap(),
        "Open dialog",
        "focus returned to the opener"
    );
    // Open again from the keyboard and close with Escape.
    s.press_key("Enter").unwrap();
    s.wait_for_text("Confirm the change?", Duration::from_secs(2))
        .expect("Enter on the focused opener reopened the dialog");
    s.press_key("Escape").unwrap();
    s.tick().unwrap();
    assert!(
        !s.has_text("Confirm the change?").unwrap(),
        "Escape closed the dialog"
    );
    assert_eq!(s.focused_name().unwrap(), "Open dialog");
}

#[test]
fn a_drop_asks_the_server_and_the_item_moves_only_once_it_confirms() {
    let mut s = match open_workspace() {
        Some(s) => s,
        None => return,
    };
    let before = vec!["Draft brief", "Review", "Ship"];
    assert_eq!(s.children_of(TASKS).unwrap(), before);
    let (ax, ay) = s.center_of("Draft brief").unwrap();
    let (_, sy, _, sh) = s.bounds_of("Ship").unwrap();
    let below_ship = sy + sh - 2.0;
    s.pointer_down(ax, ay).unwrap();
    s.pointer_move(ax, ay + 20.0).unwrap();
    s.pointer_move(ax, below_ship).unwrap();
    s.pointer_up(ax, below_ship).unwrap();
    s.tick().unwrap();
    assert_eq!(
        s.children_of(TASKS).unwrap(),
        before,
        "the item stays in place until the server confirms"
    );
    assert!(
        s.has_text("Move requested: Draft brief to position 3")
            .unwrap(),
        "the drop emitted a request"
    );
    s.wait_for_text("Moved Draft brief to position 3", Duration::from_secs(3))
        .expect("the mock server confirmed");
    assert_eq!(
        s.children_of(TASKS).unwrap(),
        vec!["Review", "Ship", "Draft brief"],
        "the application applied the confirmed move"
    );
}

#[test]
fn keyboard_move_asks_the_server_and_the_item_moves_only_once_it_confirms() {
    let mut s = match open_workspace() {
        Some(s) => s,
        None => return,
    };
    let before = vec!["Draft brief", "Review", "Ship"];
    s.click("Ship").unwrap();
    assert_eq!(s.focused_name().unwrap(), "Ship");
    s.press_key("Space").unwrap();
    assert!(
        s.value_of("Ship")
            .unwrap()
            .starts_with("Grabbed. Position 3 of 3"),
        "Space grabbed the item: {}",
        s.value_of("Ship").unwrap()
    );
    s.press_key("ArrowUp").unwrap();
    s.press_key("ArrowUp").unwrap();
    assert!(s
        .value_of("Ship")
        .unwrap()
        .starts_with("Grabbed. Position 1 of 3"));
    assert_eq!(
        s.children_of(TASKS).unwrap(),
        before,
        "a proposal moves nothing"
    );
    s.press_key("Enter").unwrap();
    assert_eq!(
        s.children_of(TASKS).unwrap(),
        before,
        "the item stays in place until the server confirms"
    );
    assert!(s.has_text("Move requested: Ship to position 1").unwrap());
    s.wait_for_text("Moved Ship to position 1", Duration::from_secs(3))
        .expect("the mock server confirmed");
    assert_eq!(
        s.children_of(TASKS).unwrap(),
        vec!["Ship", "Draft brief", "Review"]
    );
    // Move to a drop zone with the keyboard: grab, Tab to the zone, Enter.
    s.click("Review").unwrap();
    s.press_key("Space").unwrap();
    s.press_key("Tab").unwrap();
    assert_eq!(s.focused_name().unwrap(), "Archive");
    s.press_key("Enter").unwrap();
    assert!(s.has_text("Move requested: Review to Archive").unwrap());
    assert_eq!(
        s.children_of(TASKS).unwrap(),
        vec!["Ship", "Draft brief", "Review"]
    );
    s.wait_for_text("Archived: Review", Duration::from_secs(3))
        .expect("the mock server confirmed the archive");
    assert_eq!(s.children_of(TASKS).unwrap(), vec!["Ship", "Draft brief"]);
}

#[test]
fn layout_regions_expose_landmarks_and_the_collapsible_toggles() {
    let mut s = match open_workspace() {
        Some(s) => s,
        None => return,
    };
    assert_eq!(
        s.root_roles().unwrap(),
        vec!["Banner", "Navigation", "Main"],
        "top bar, sidebar and main are landmarks"
    );
    assert_eq!(
        s.children_of("Workspace shell sidebar").unwrap(),
        vec!["Projects", "Projects"],
        "the header and its region"
    );
    assert!(s.has_text("Alpha").unwrap());
    // The header and its region share the name. `click` takes the last match, so tap the first one.
    let (hx, hy) = s.center_of("Projects").unwrap();
    s.tap(hx, hy).unwrap();
    assert!(!s.has_text("Alpha").unwrap(), "collapsed");
    s.press_key("Space").unwrap();
    assert!(
        s.has_text("Alpha").unwrap(),
        "expanded again from the keyboard"
    );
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
    // about:blank, not the default URL: that points at 127.0.0.1:8000, and a screenshot of Chromium's
    // connection-refused page never returns where nothing listens (the CI lane), while a host that has
    // some other server there passes by accident.
    let config = cdp_runner::Config {
        url: "about:blank".to_string(),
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
        ("textbox", "Filter Reference"),
        ("textbox", "Filter Owner"),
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
    // The filter row is its own row of cells, each holding a named textbox.
    assert!(
        find_ax(&nodes, "textbox", "Filter Age").is_none(),
        "unfilterable column has no filter control"
    );
    let filter = find_ax(&nodes, "textbox", "Filter Owner").unwrap();
    let filter_cell = parent(filter).expect("textbox has a parent");
    assert_eq!(filter_cell.role, "cell");
    let filter_row = parent(filter_cell).expect("cell has a parent");
    assert_eq!(filter_row.role, "row");
    assert_eq!(parent(filter_row).map(|t| t.role.as_str()), Some("table"));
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
    assert_eq!(attr(&mut session, "[role=table]", "aria-rowcount"), "1002");
    assert_eq!(
        attr(&mut session, "[role=columnheader]", "aria-sort"),
        "none"
    );
    assert_eq!(attr(&mut session, "[role=row]", "aria-rowindex"), "1");
    // Header row is 1, filter row is 2, data rows follow.
    assert_eq!(
        attr(
            &mut session,
            "[role=row]:has([role=textbox])",
            "aria-rowindex"
        ),
        "2"
    );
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
// Instanced solid draws — they must not break the draws that follow them.
// ---------------------------------------------------------------------------

/// Hand the app the bundled test font, which the example page does not load itself.
fn load_test_font(session: &mut cdp_runner::BrowserSession) {
    let font = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../wham-test/assets/Fallback.ttf"),
    )
    .expect("read font");
    const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b64 = String::new();
    for chunk in font.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |a, (i, b)| a | (*b as u32) << (16 - 8 * i));
        for k in 0..4 {
            if k <= chunk.len() {
                b64.push(B64[(n >> (18 - 6 * k) & 63) as usize] as char);
            } else {
                b64.push('=');
            }
        }
    }
    session.eval("window.__f=''").expect("init font buffer");
    for part in b64.as_bytes().chunks(200_000) {
        let part = std::str::from_utf8(part).expect("ascii");
        session
            .eval(&format!("window.__f+='{part}';'ok'"))
            .expect("font chunk");
    }
    session
        .eval("window.__app.set_font_bytes(Uint8Array.from(atob(window.__f),c=>c.charCodeAt(0)));'ok'")
        .expect("set font");
}

/// Render a frame and count the dark canvas pixels: text glyphs, the caret.
fn dark_pixels(session: &mut cdp_runner::BrowserSession) -> usize {
    let js = "(function(){window.__app.frame(performance.now());\
        const c=document.getElementById('app');\
        const t=document.createElement('canvas');t.width=c.width;t.height=c.height;\
        const x=t.getContext('2d');x.drawImage(c,0,0);\
        const d=x.getImageData(0,0,t.width,t.height).data;let n=0;\
        for(let i=0;i<d.length;i+=4){if(d[i]<110&&d[i+1]<110&&d[i+2]<110)n++;}\
        return String(n);})()";
    session
        .eval(js)
        .expect("count pixels")
        .parse()
        .expect("pixel count")
}

#[test]
fn instanced_solid_draws_do_not_blank_the_text_drawn_after_them() {
    let pkg = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/web/pkg");
    if !pkg.join("ui_wasm.js").exists() {
        eprintln!("SKIP: examples/web/pkg is not built (wasm-bindgen output missing)");
        return;
    }
    let mut session = match launch_or_skip() {
        Some(s) => s,
        None => return,
    };
    session.navigate_to_app().expect("app");
    load_test_font(&mut session);
    session.open_dynamic_form().expect("form");
    // The form's button and field rows are solid commands of four or more quads, so they
    // take the instanced path. The labels are drawn after them.
    let labels = dark_pixels(&mut session);
    assert!(
        labels > 300,
        "the labels vanished: only {labels} dark pixels"
    );
    // Focusing a field adds the focus ring, another instanced draw.
    session.fill_form_valid_input().expect("focus and type");
    let typed = dark_pixels(&mut session);
    assert!(
        typed > 300,
        "the page went blank after the focus ring: {typed} dark pixels"
    );
}

#[test]
fn an_open_select_does_not_blank_the_text_drawn_after_it() {
    let pkg = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/web/pkg");
    if !pkg.join("ui_wasm.js").exists() {
        eprintln!("SKIP: examples/web/pkg is not built (wasm-bindgen output missing)");
        return;
    }
    let mut session = match launch_or_skip() {
        Some(s) => s,
        None => return,
    };
    session.navigate_to_app().expect("app");
    load_test_font(&mut session);
    // The register form holds text inputs and the Role select.
    session.click("Register").expect("register mode");
    session.click("Role").expect("open select");
    let expanded = session
        .eval("(function(){let r='';const w=(n)=>{if(!n)return;if(n.name&&n.name.includes('Role')&&n.state&&n.state.expanded)r='open';(n.children||[]).forEach(w);};w(window.__a11y&&window.__a11y.root);return r;})()")
        .expect("expanded state");
    assert_eq!(expanded, "open", "the Role select did not open");
    // The focus ring and the dropdown panel are solid draws. Every label is drawn after them.
    let open = dark_pixels(&mut session);
    assert!(
        open > 300,
        "the page went blank with the select open: {open} dark pixels"
    );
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

// ---------------------------------------------------------------------------
// Role-and-name steps on the canvas app — the generic library reads the demo
// through its accessibility mirror, with no knowledge of `window.__app`.
// Clicking goes through the demo flows: the mirror is clipped to one pixel for
// screen readers, so a real mouse click at its box never reaches the canvas.
// ---------------------------------------------------------------------------

#[test]
fn role_and_name_steps_read_the_canvas_app_through_its_mirror() {
    let pkg = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/web/pkg");
    if !pkg.join("ui_wasm.js").exists() {
        eprintln!("SKIP: examples/web/pkg is not built (wasm-bindgen output missing)");
        return;
    }
    let mut session = match launch_or_skip() {
        Some(s) => s,
        None => return,
    };
    session.navigate_to_app().expect("app");
    let wait = std::time::Duration::from_secs(5);
    let home = session
        .wait_for("button", "Dynamic Validation", wait)
        .expect("home");
    assert!(home.backend_node_id > 0);
    session.open_dynamic_form().expect("open the form");
    let field = session
        .wait_for("textbox", "Username", wait)
        .expect("the form opened");
    assert_eq!(field.role, "textbox");
    // A step that names nothing on this page fails with the page's own roles listed.
    let err = session
        .query("button", "Nowhere")
        .expect_err("no such button")
        .to_string();
    assert!(
        err.contains("name \"Nowhere\"") && err.contains("textbox \"Username\""),
        "{err}"
    );
}

/// Eight sessions launched at the same moment each reach their own page.
#[test]
fn eight_parallel_launches_reach_their_own_pages() {
    if cdp_runner::find_chrome_bin().is_none() {
        eprintln!("SKIP: no Chrome/Chromium binary found, skipping parallel launch test");
        return;
    }
    let handles: Vec<_> = (0..8)
        .map(|i| {
            std::thread::spawn(move || {
                let url = format!("data:text/html,<title>page-{}</title>", i);
                let options = cdp_runner::LaunchOptions {
                    port: 0,
                    ..cdp_runner::LaunchOptions::default()
                };
                let mut session =
                    cdp_runner::BrowserSession::open(&url, &options).expect("session opens");
                // `open` returns once the target exists. Under load the page has not committed its
                // title yet, so read it until it is there.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
                loop {
                    let title = session.eval("document.title").expect("title");
                    if !title.is_empty() || std::time::Instant::now() > deadline {
                        break title;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            })
        })
        .collect();
    let mut titles: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    titles.sort();
    let want: Vec<String> = (0..8).map(|i| format!("page-{}", i)).collect();
    let mut want_sorted = want;
    want_sorted.sort();
    assert_eq!(titles, want_sorted);
}
