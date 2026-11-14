//! The wasm bundle the demo page loads.
//!
//! `examples/web/app.js` imports `./pkg/ui_wasm.js`. `wham/.gitignore` ignores
//! `examples/web/pkg/`, so a fresh checkout has no bundle. The page then loads
//! without the app and every test that waits for it times out with
//! `hasApp:false`. [`ensure_wasm_bundle`] builds the bundle once when it is
//! missing, and fails with the missing tool named when it cannot.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

/// Serialises builds inside one test binary. Tests run on many threads.
static BUILD: Mutex<()> = Mutex::new(());

fn wham_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn bundle_present(pkg: &Path) -> bool {
    pkg.join("ui_wasm.js").is_file() && pkg.join("ui_wasm_bg.wasm").is_file()
}

fn run(cmd: &mut Command, what: &str) -> Result<(), String> {
    let out = cmd
        .output()
        .map_err(|e| format!("wasm bundle: cannot run {what}: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let tail: Vec<&str> = err.lines().rev().take(20).collect();
    let tail: Vec<&str> = tail.into_iter().rev().collect();
    Err(format!(
        "wasm bundle: {what} failed ({}):\n{}",
        out.status,
        tail.join("\n")
    ))
}

/// Make sure `examples/web/pkg` holds the built app. Builds `ui-wasm` for
/// `wasm32-unknown-unknown` and runs `wasm-bindgen --target web` when the
/// bundle is missing. `CDP_REBUILD_WASM=1` rebuilds it even when present.
pub fn ensure_wasm_bundle() -> Result<(), String> {
    let _guard = BUILD.lock().unwrap_or_else(|e| e.into_inner());
    let root = wham_root();
    let pkg = root.join("examples/web/pkg");
    let rebuild = std::env::var("CDP_REBUILD_WASM").is_ok_and(|v| v == "1");
    if !rebuild && bundle_present(&pkg) {
        return Ok(());
    }
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    run(
        Command::new(&cargo)
            .current_dir(&root)
            .args([
                "build",
                "-p",
                "ui-wasm",
                "--target",
                "wasm32-unknown-unknown",
                "--release",
            ]),
        "cargo build -p ui-wasm --target wasm32-unknown-unknown (needs `rustup target add wasm32-unknown-unknown`)",
    )?;
    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"));
    let wasm = target_dir.join("wasm32-unknown-unknown/release/ui_wasm.wasm");
    if !wasm.is_file() {
        return Err(format!("wasm bundle: {} was not built", wasm.display()));
    }
    let staging = root.join("examples/web/pkg.building");
    let _ = std::fs::remove_dir_all(&staging);
    run(
        Command::new("wasm-bindgen")
            .arg(&wasm)
            .args(["--target", "web", "--out-name", "ui_wasm", "--out-dir"])
            .arg(&staging),
        "wasm-bindgen (install the version Cargo.lock pins with `cargo install wasm-bindgen-cli --version <it>`)",
    )?;
    let _ = std::fs::remove_dir_all(&pkg);
    std::fs::rename(&staging, &pkg)
        .map_err(|e| format!("wasm bundle: install {}: {e}", pkg.display()))
}
