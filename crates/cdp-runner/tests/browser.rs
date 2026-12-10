//! Browser tests of the generic driver: a real Chromium and no app page. They need no Wham crate.
//! A missing Chromium skips the test on a developer host. In the CI image `CDP_CHROME_BIN` names one.

#[path = "../../../ci/skip_log.rs"]
mod skip_log;

/// Launch Chromium and capture a screenshot of its blank page. This runs the
/// bought transport end to end: `ureq` reads /json/list, `tungstenite` opens the
/// CDP socket, and `base64` decodes the PNG that Chromium sends.
#[test]
fn chromium_session_captures_a_blank_page() {
    // about:blank: a screenshot of Chromium's connection-refused page never returns where nothing listens.
    let mut session = match cdp_runner::BrowserSession::open(
        "about:blank",
        &cdp_runner::LaunchOptions::default(),
    ) {
        Ok(session) => session,
        Err(ref e) if e == cdp_runner::NO_BROWSER => {
            skip_log::record_skip(
                env!("CARGO_CRATE_NAME"),
                "no Chrome/Chromium binary found, skipping CDP transport test",
            );
            return;
        }
        Err(e) => panic!("browser session launch failed: {}", e),
    };
    let png = session.screenshot_png().expect("screenshot failed");
    let image = image::load_from_memory(&png).expect("the screenshot is not a PNG");
    assert!(image.width() > 0 && image.height() > 0, "empty screenshot");
}

/// Eight sessions launched at the same moment each reach their own page.
#[test]
fn eight_parallel_launches_reach_their_own_pages() {
    if cdp_runner::find_chrome_bin().is_none() {
        skip_log::record_skip(
            env!("CARGO_CRATE_NAME"),
            "no Chrome/Chromium binary found, skipping parallel launch test",
        );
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
