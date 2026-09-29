# Dependency budget

Every crate in `Cargo.lock` needs one line here. A crate with no line gets rewritten or removed.

## Named exceptions

These are never rewritten in melt. Not as a milestone, not as an experiment. Each has a reason.

| Dependency | Reason |
|---|---|
| Linux kernel | namespaces, cgroups, overlayfs. Not software melt writes. |
| Chromium | browser probes. No credible rewrite exists. |
| TLS implementation | one mistake leaks every secret. Use a reviewed crate. |
| Cryptographic primitives (AEAD, KDF, hashing) | same reason as TLS. Use reviewed crates. |

Exact crate names for TLS and cryptography are chosen in M2 and listed below once chosen.

## Current dependencies

Every `melt-*` crate is standard library only.

`examples/wham-demo` imports wham, a sibling superfield repo at `../wham`. It is imported as the exemplar wasm renderer for `melt-ui`, not to be replaced. `melt-ui` itself is standard library only.

| Crate | Used by | Reason |
|---|---|---|
| `ui-core` (wham) | `wham-demo` | wham's host-side form model and widgets. The point of the demo. |
| `ui-wasm` (wham) | `wham-demo`, `wasm32` only | wham's WebGL2 renderer and wasm-bindgen glue. |
| `serde`, `serde_json` | via wham | wham's form model serialization. wham's decision. |
| `regex` | via wham | wham's validation rules. wham's decision. |
| `unicode-segmentation` | via wham | wham's text editing. wham's decision. |
| `thiserror`, `once_cell` | via wham | wham's error and lazy-static helpers. wham's decision. |
| `wasm-bindgen`, `js-sys`, `web-sys` | via wham, `wasm32` only | the only way to reach WebGL2 from wasm. |

Crates that arrive through wham are wham's to justify. melt lists them so the lockfile stays readable.

## Rules for adding a line

- Name the crate and the melt crate that uses it.
- Give one sentence on why a rewrite is not worth it.
- Prefer a crate with no dependencies of its own.
