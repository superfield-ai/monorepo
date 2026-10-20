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
    s.click("Projects").unwrap();
    assert!(!s.has_text("Alpha").unwrap(), "collapsed");
    s.press_key("Space").unwrap();
    assert!(
        s.has_text("Alpha").unwrap(),
        "expanded again from the keyboard"
    );
}
