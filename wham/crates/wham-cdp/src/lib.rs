//! The Wham demo's browser test flows.
//!
//! These drive `wham/examples/web` (the wasm build of `ui-wasm`) in Chromium through the generic
//! `cdp-runner` driver at `crates/cdp-runner`. The driver knows no Wham crate. This crate does, so it
//! is part of Wham: research kept outside the default gates (`docs/engineering-strategy.md`, "What
//! CI evidence covers"). `bash scripts/ci-gates.sh wham` runs its tests.

mod bundle;
mod demo;

pub use bundle::ensure_wasm_bundle;
pub use demo::{examples_web_dir, run, AxNode, Config, DemoSession};
