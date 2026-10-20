//! Probe for `melt/scripts/check-ui-wasm-probe.sh`. It builds for wasm32-unknown-unknown
//! and touches the wire types, so a wasm app can use them without `melt-http`.
//!
//! Canonical document: `melt/docs/design/ui.md` (the `serve` feature).

pub use melt_ui::wire;
