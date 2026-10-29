# Architecture

## System Overview

wham (formerly wasm-ui) is a GPU-rendered forms library. All UI widgets, text, and interaction render via WebGL2 on a single `<canvas>`. There are zero DOM form elements. The architecture is split between a platform-agnostic Rust core and a thin browser-specific WASM binding layer.

```
┌─────────────────────────────────────────────────────────┐
│                      Browser                            │
│  ┌──────────────┐  ┌──────────────┐  ┌───────────────┐  │
│  │  DOM / A11y  │  │ Canvas / GL  │  │  JS Runtime   │  │
│  │   Mirror     │  │   Context    │  │  (events, sw) │  │
│  └──────┬───────┘  └──────┬───────┘  └───────┬───────┘  │
│         │                 │                  │          │
│  ┌──────┴─────────────────┴──────────────────┴───────┐  │
│  │               ui-wasm (wasm-bindgen)               │  │
│  │  renderer.rs │ atlas.rs │ demo.rs │ lib.rs         │  │
│  └──────────────────────┬────────────────────────────┘  │
│                         │                               │
│  ┌──────────────────────┴────────────────────────────┐  │
│  │                    ui-core                         │  │
│  │  ui.rs │ text.rs │ form.rs │ batch.rs │ hit_test  │  │
│  │  validation.rs │ accessibility.rs │ state.rs      │  │
│  │  input.rs │ theme.rs │ types.rs │ rest.rs         │  │
│  └───────────────────────────────────────────────────┘  │
└─────────────────────────────────────────────────────────┘
```

## Crate Boundaries

### `ui-core` (platform-agnostic)

Pure Rust. No `wasm-bindgen`, no browser APIs. Testable with `cargo test`.

| Module | Responsibility |
|---|---|
| `ui.rs` | Immediate-mode widget API (`begin_frame` / `end_frame` loop), focus management, layout, ID generation |
| `text.rs` | `TextBuffer` — grapheme-aware text editing, selection, caret, undo/redo, IME composition spans |
| `form.rs` | Form model — field tree, groups, repeatable collections, `History<FormState>` for undo/redo |
| `validation.rs` | Field-level and cross-field validation rules (required, regex, email, numeric ranges) |
| `batch.rs` | `Batcher` — collects draw items (quads + text runs) into vertex/index buffers and draw commands |
| `hit_test.rs` | Spatial grid (48px cells) for O(1) pointer-to-widget hit testing |
| `accessibility.rs` | Generates accessibility tree (roles, labels, values, states, bounds) for the DOM mirror |
| `input.rs` | Input event types and routing |
| `state.rs` | Copy-on-write state management |
| `theme.rs` | Neutral default theme, dark mode support, `Theme::from_table` |
| `tokens.rs` | Generic named tokens (colours, lengths, radii, text styles) with light and dark variants; no built-in palette or brand |
| `types.rs` | Shared types (Rect, Color, etc.) |
| `rest.rs` | Trait-based HTTP client for form submission (optimistic updates, retry, rollback) |

### `wham-font` (shared by layout and drawing)

Depends on `wham-core`. It has no browser dependency. `ui-core` measures with it and `ui-wasm` draws with it, so a width measured in layout is the width drawn.

| Module | Responsibility |
|---|---|
| `glyph.rs` | Glyph rasterizer — `skrifa` parses and scales outlines, `ab_glyph_rasterizer` fills coverage |
| `fonts.rs` | Font registry — families, faces by weight and slant, variable axes (`wght`, `wdth`, `opsz`, `slnt`, custom tags) with queryable ranges, OpenType feature settings by tag, fallback chains, WOFF2 unwrapping, HarfRust shaping (kerning, ligatures, measured advances), caret offsets per character boundary, itemization of a line into runs of one bidi level and script shaped in visual order |
| `itemize.rs` | Splits a line into runs of one bidirectional level and one script, in visual order (levels from `unicode-bidi`, scripts from HarfRust) |

A headless `Ui` starts with `FontRegistry::with_test_font()`, the synthetic test font. The wasm runtime swaps in the registry the atlas shapes with (`Ui::set_font_registry`). Widgets take their default `TextStyle` from the theme's `text_styles` (roles body, label, heading).

### `ui-wasm` (browser-specific)

Depends on `ui-core`. Uses `wasm-bindgen` for JS interop.

| Module | Responsibility |
|---|---|
| `renderer.rs` | WebGL2 renderer — VBO/IBO management, shader compilation, draw call dispatch, atlas texture upload |
| `atlas.rs` | Glyph texture atlas — caches bitmaps from `glyph.rs` keyed by font instance and glyph id, dirty-rect tracking, partial GPU upload, shaped-line cache |
| `demo.rs` | `DemoApp` — reference application wiring form schemas, text buffers, and rendering loop |
| `lib.rs` | `wasm-bindgen` entry points, event forwarding from JS |

### `examples/web` (host page)

| File | Responsibility |
|---|---|
| `app.js` | Event listeners (pointer, keyboard, IME, clipboard), `AccessibilityMirror`, `requestAnimationFrame` loop |
| `textarea.js` | Hidden textarea proxy: moves under the touch before focus, then covers the focused widget in page coordinates |
| `index.html` | Canvas element, script loading |
| `sw.js` | Service worker — cache-first static, network-first API, offline submission queue |

## Data Flow Per Frame

```
1. JS event listeners capture pointer/keyboard/IME events
2. Events forwarded to WASM via wasm-bindgen calls
3. ui-core begin_frame():
   a. Process input events → update focus, selection, text buffers
   b. Run immediate-mode widget tree → widgets submit quads to Batcher
   c. Run validation on dirty fields
   d. Generate accessibility tree diff
4. ui-core end_frame():
   a. Batcher produces final vertex/index buffers + draw commands
   b. Accessibility tree serialized to JSON
5. ui-wasm renderer.render():
   a. Rasterize new glyphs into atlas (`glyph.rs`: skrifa + ab_glyph_rasterizer)
   b. Upload dirty atlas region to GPU (texSubImage2D)
   c. Upload vertex/index data to GPU (bufferData)
   d. Execute draw commands (drawElements with scissor rects)
6. JS reads accessibility JSON, patches DOM mirror
```

## Memory Architecture

Three memory domains exist simultaneously:

1. **Wasm linear memory** — Rust heap (vertex buffers, text buffers, form state, atlas pixel data). Grows via `memory.grow`, never shrinks. Managed by dlmalloc.
2. **JS heap** — DOM mirror nodes, event objects, wasm-bindgen prevent handle table. Managed by browser GC.
3. **GPU memory** — Atlas texture(s), VBO, IBO. Managed by WebGL driver. Subject to context loss.

Cross-boundary data copies happen at:
- Event forwarding (JS → Wasm): small, per-event
- Vertex buffer upload (Wasm → GPU): per-frame, proportional to visible widget count
- Atlas upload (Wasm → GPU): per-frame, only dirty rect
- Accessibility tree (Wasm → JS): per-frame, serialized JSON

See `docs/technical/rust-wasm-memory-constraints.md` for the full memory analysis.

## Key Architectural Decisions

| Decision | Rationale |
|---|---|
| Immediate-mode UI | Avoids persistent widget trees that fragment Wasm linear memory over time. Arena-friendly allocation pattern. |
| Single canvas, zero DOM widgets | Full rendering control, consistent cross-platform appearance, eliminates DOM layout cost. |
| `skrifa` + `ab_glyph_rasterizer` for glyph rasterization | Pure Rust, no system font dependencies, works in Wasm without FFI. Replaced `fontdue` on 20 October 2026: its `ttf-parser` dependency is unmaintained (RUSTSEC-2026-0192) with no fixed release, and skrifa is the replacement the advisory names. |
| `harfrust` for shaping, `wuff` for WOFF2 | Bought, not built, by the monorepo's buy-versus-build procedure (`docs/engineering-strategy.md` section 3, steps 4 and 5): shaping and the WOFF2 codec are inert computation bound to public specs, and the contribution rule forbids rewriting mature libraries. HarfRust (MIT) is the HarfBuzz port that reads fonts through `read-fonts`, the parser `skrifa` already uses, so it brings no `ttf-parser` (`rustybuzz` would, and `crates/wham-font/tests/no_ttf_parser.rs` forbids it). `wuff` (MIT) is a pure Rust WOFF2 decoder with `default-features = false, features = ["brotli"]`, which pulls `brotli-decompressor` (BSD-3-Clause or MIT) and `bytes` (MIT). `skrifa` moved to 0.49 so both share one `read-fonts` (0.46). Wham itself stays MIT or Apache-2.0. These licences are permissive and compatible. The monorepo's licence audit script was removed on 24 October 2026, so the check is this entry. |
| `unicode-bidi` for mixed-direction text | Bought, not built, by the same procedure: the Unicode Bidirectional Algorithm (UAX 9) is inert computation bound to a public spec, and the contribution rule forbids rewriting it. `unicode-bidi` 0.3 is licensed MIT OR Apache-2.0, is pure Rust, builds for Wasm, and was already in the workspace lock through `stringprep`, so it adds no new crate to the lock. Wham uses `default-features = false, features = ["std", "hardcoded-data"]`. Script itemization needs no crate: HarfRust already carries the script table it uses to pick a shaping plan. The `ttf-parser` ban is unaffected. Added 24 October 2026 (`wham-font-features-and-axes`). |
| Fonts are declared by the app, never shipped | Wham ships only synthetic test fonts (`crates/wham-font/tests/fonts`, drawn by `scripts/gen-test-fonts.py`, dual licensed like wham). Product fonts and icon fonts come from the app or a kit, which declares them once with `declare_font_face`. This supersedes non-goal NG7 in `ENGINEERING.md`. |
| Spatial hit-test grid (not tree) | O(1) lookup, cache-friendly, simpler than quad-tree for flat widget layouts. |
| Copy-on-write form state | Enables undo/redo without deep cloning on every mutation (uses `Arc` sharing). |
| Hidden textarea for mobile input | Required for iOS Safari virtual keyboard activation; native `<textarea>` gets OS-level IME support for free. |
| Accessibility DOM mirror | Canvas has no semantic structure; a hidden DOM tree provides screen reader access via ARIA. |
