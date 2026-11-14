# Chromium-Driven Testing

`cdp-runner` (at `crates/cdp-runner` in the monorepo root, no Wham crate) is a test library that drives a real Chromium over the Chrome DevTools Protocol. Any crate opens any URL through it and selects elements by accessibility role and name, the way a screen reader would. It buys the protocol plumbing and never hand-writes it:

- `tungstenite` is the WebSocket client. It sends a random key on each connection. It refuses a server whose Sec-WebSocket-Accept does not match.
- `ureq` makes the HTTP calls to Chromium's `/json` endpoints.
- `tiny_http` serves a test's static files on loopback. It replaced the `python3 -m http.server` the runner used to spawn.
- `base64` decodes the PNG screenshots.

Its own unit tests run a local server that answers with a wrong Sec-WebSocket-Accept. The client must refuse it. They need no browser.

## The library

```rust
use cdp_runner::{BrowserSession, LaunchOptions};

let mut s = BrowserSession::open(url, &LaunchOptions::default())?;
s.navigate(url)?;
s.query("heading", "Record PO-1042")?;          // the element, with its value and properties
s.type_into("textbox", "Owner", "ops-a")?;      // DOM.focus, then Input.insertText
s.click_element("button", "Submit")?;           // DOM.getBoxModel, then Input.dispatchMouseEvent
s.wait_for("status", "Submitted", timeout)?;    // query, retried
s.upload_files("button", "Attachment", &[path])?; // DOM.setFileInputFiles
let png = s.screenshot_png()?;                  // Page.captureScreenshot
```

The role and name come from Chromium's accessibility tree (`Accessibility.getFullAXTree`). When Chromium computes no name for a node, as for a `status` or `listitem`, the name is the node's visible text. A step whose element is missing fails with a `StepError` that names the role, the name, and what the page exposes instead:

```
no element with role "button" and name "Approve"; the page has: heading "Record PO-1042", textbox "Owner", button "Submit"
```

The external test that proves the library is `melt/crates/melt-ui/tests/browser_steps.rs`. It serves a page from melt-http and walks a record through four lifecycle states, uploads a file, and runs the defeat case above.

## The browser

Chromium is found in this order: `CDP_CHROME_BIN`, the pinned Chrome for Testing build, the newest Playwright build under `~/.cache/ms-playwright`, then `PATH`. A browser test that finds none fails with `chrome binary not found`.

The pin is `cdp_runner::pin::CHROME_VERSION` with the sha256 of the first verified download, recorded on 20 October 2026 because Chrome for Testing publishes no checksum. `crates/cdp-runner/scripts/install-chrome.sh` downloads that archive, refuses any other digest, and unpacks it under `~/.cache/cdp-runner` (or `$CDP_CACHE_DIR`). A unit test keeps the script and the constants equal.

```bash
bash crates/cdp-runner/scripts/install-chrome.sh
```

## The Wham demo

The demo flows (`DemoSession::launch`, `navigate_to_app`, `navigate_to_scenario`, `choose_file`, ...) know the demo app at `examples/web` and its `window.__app`. `launch` serves `examples/web` from the process on a free loopback port.

```bash
cd crates/ui-wasm && wasm-pack build --target web --out-dir ../../examples/web/pkg
cargo run -p wham-cdp      # the six-step demo walk
cargo test -p wham-cdp     # the demo's browser tests, plus the unit tests
```

Each run launches Chromium in a clean temporary profile that no other launch shares. With port 0 Chromium picks its own debug port and cdp-runner reads it from `DevToolsActivePort`. A failed launch reports Chromium's exit status and the last 20 lines of its stderr. `BrowserSession::launch` builds the wasm bundle into `examples/web/pkg` (ignored by git) on first use with `cdp_runner::ensure_wasm_bundle`. It needs the `wasm32-unknown-unknown` target and the `wasm-bindgen` CLI at the version `Cargo.lock` pins, and fails naming the missing tool. `CDP_REBUILD_WASM=1` rebuilds a present bundle. The `ci` mode of `scripts/ci-gates.sh` runs `cargo test -p cdp-runner --lib`, then the browser tests (`cargo test -p wham-cdp --test cdp -- --test-threads=2`) as a step of their own on the CI image's Chromium. The `platform` lane runs no wham browser tests.

### Environment Variables
- `CDP_CHROME_BIN`: path to a Chromium or Chrome binary, ahead of the pin.
- `CDP_CACHE_DIR`: where the pinned browser is installed (default `~/.cache/cdp-runner`).
- `CDP_URL`: the demo page (default `http://127.0.0.1:8000/index.html`; the host and port are replaced by the static server's).
- `CDP_PORT`: remote debugging port (default: `0`, Chromium picks a free port).
- `CDP_HEADLESS`: `1` or `0`.
- `CDP_NO_SERVER`: `1` to open `CDP_URL` as given, with no static server.
- `CDP_NO_CHROME`: `1` to skip launching Chromium (tests will fail if set).
- `CDP_CHROME_ARGS`: extra Chromium flags, space separated. A host that disables unprivileged user namespaces needs `--no-sandbox`.

## Interaction Tests

The `workspace` demo scenario (`?scenario=workspace`) exercises the machinery in [interaction.md](interaction.md). Four tests in `crates/wham-cdp/tests/cdp.rs` drive it through `BrowserSession` helpers such as `press_key`, `pointer_down`, `children_of` and `focused_name`:

- `focus_trap_keeps_tab_inside_the_dialog_and_escape_returns_focus`
- `a_drop_asks_the_server_and_the_item_moves_only_once_it_confirms`
- `keyboard_move_asks_the_server_and_the_item_moves_only_once_it_confirms`
- `layout_regions_expose_landmarks_and_the_collapsible_toggles`

The demo's mock server confirms a move 900 ms after it is requested. The drag tests assert the list order is unchanged right after the drop, then changed after the confirmation. Defeat run: make `request_workspace_move` in `crates/ui-wasm/src/demo.rs` apply the move at once, rebuild the WASM, and both drag tests fail on the order check.

Run the suite serially, because each test starts its own Chromium:

```bash
cargo test -p wham-cdp --test cdp -- --test-threads=1
```

## Visual Regression Testing

The CDP runner includes pixel-diff visual regression testing. Each screenshot
captured during a test run is compared against a committed baseline image in
`tests/screenshots/baseline/`.

### Generating / Updating Baselines

```bash
CDP_SCREENSHOT_DIR=screenshots CDP_UPDATE_BASELINES=1 cargo test -p wham-cdp -- --nocapture
```

This captures screenshots and copies them into `tests/screenshots/baseline/`.
Commit the updated baseline PNGs alongside your code changes.

### How Comparison Works

- Each screenshot is compared pixel-by-pixel against its baseline PNG.
- Per-channel tolerance of 3 (out of 255) absorbs minor anti-aliasing variance.
- The test fails if more than 0.1% of pixels differ beyond tolerance.
- On failure, three debug images are written to the screenshot output directory:
  - `<name>_baseline.png` -- the expected reference image
  - `<name>_actual.png` -- what the test produced
  - `<name>_diff.png` -- changed pixels highlighted in magenta

### Environment Variables

| Variable | Default | Purpose |
|---|---|---|
| `CDP_SCREENSHOT_DIR` | (none) | Directory for captured screenshots |
| `CDP_BASELINE_DIR` | `tests/screenshots/baseline` | Directory containing baseline PNGs |
| `CDP_UPDATE_BASELINES` | `0` | Set to `1` to overwrite baselines instead of comparing |
| `CDP_DIFF_THRESHOLD` | `0.001` | Max fraction of differing pixels before failure (0.001 = 0.1%) |

### Deterministic Rendering

For baselines to be meaningful, rendering must be deterministic:
- Fixed viewport size (1280x720) and device pixel ratio
- Headless Chromium with a pinned version in CI
- No cursor blink or animations during capture
- Baselines must be regenerated when the CI OS image or Chromium version changes

## Host Page Unit Tests

The hidden textarea logic lives in `examples/web/textarea.js`. Its tests need no browser. Run them from the repository root:

```bash
bun test wham/examples/web
```

The tests check where the textarea sits when it takes focus. iOS Safari scrolls the page to the focused element. A real iPhone is still needed to confirm the keyboard behaviour end to end.

## Notes
- The demo flows click the canvas at the bounds the app's own accessibility tree reports (1280x720 layout).
- The role-and-name steps read the demo through its mirror, so `query` and `wait_for` work on it. They click the DOM node behind the accessibility node, and the demo's mirror is clipped to one pixel for screen readers, so a click there never reaches the canvas. Click the demo through its flows.

## Shape Pixel Tests

`cargo test -p wham-cdp --test shapes` renders rounded rectangles with per-corner radii, a pill, a circle, a 1-pixel border, a chevron polygon and a soft shadow at 1x and 2x, in one draw call. It reads the pixels back from a real WebGL2 context in Chromium and compares them with the CPU twin of the shader in `wham-core/src/shape.rs`.

The test page uses the same GLSL (`wham_core::shape::glsl`), vertex packing (`ShapeVertex::write_floats`) and attribute table (`SHAPE_ATTRIBS`) as `ui-wasm`'s renderer. It does not load the wasm module. A missing Chromium fails the test. Headless Chromium that cannot use its sandbox needs `--no-sandbox` in the binary named by `CDP_CHROME_BIN`.

The defeat run `edge_tests_fail_without_antialiasing` renders the same scene with a shader whose coverage is a hard step and whose polygon feather alpha is snapped to 1. The edge assertions must fail on that image at 1x and 2x. The render runs outside the panic catch, so a missing Chromium fails the defeat test rather than passing it.
