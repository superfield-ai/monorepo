# UI model and wire format

`melt-ui` builds a tree of typed nodes on the server for each request. It sends the tree as one JSON message. A renderer draws it. The first renderers are server-side HTML and wham.

## Message

```json
{ "version": 1, "root": { "kind": "screen", "title": "...", "children": [] } }
```

A reader refuses a `version` other than the one it knows. It refuses an unknown `kind` and an unknown shape. Nothing is ignored.

## Node kinds

Each node names its kind in the `kind` field. Containers hold `children`.

| kind | fields |
| --- | --- |
| `screen` | `title`, `children` |
| `section` | `title`, `children` |
| `table` | `id`, `columns` (`id`, `label`, `sortable`, `filterable`), `rows`, optional `sort` (`column`, `dir`), `filters` (`column`, `value`) |
| `list` | `items` |
| `timeline_entry` | `at`, `actor`, `title`, optional `detail` |
| `key_value` | `entries` (`label`, `value`) |
| `banner` | `tone` (`info`, `warning`, `error`), `text` |
| `form` | `id`, `fields` (`id`, `label`, `required`, `value`), `submit_label` |
| `file_input` | `id`, `label`, optional `accept` (media types) |
| `action_button` | `id`, `label` |

## Renderer contract

A renderer draws the tree and keeps no state the server does not hold. It reports only the `id` of an action, a form with its field values, or a file input with its file. Sort and filter changes go back to the server, which sends a new tree.

Code: `melt/crates/melt-ui/src/wire.rs`. Proof: `melt/crates/melt-ui/tests/wire_model.rs`.

## Serving the host page and wasm

`melt_ui::Assets` mounts two routes on a `melt-http` router. No other server and no scripting language is involved.

| Route | Content type | Cache-Control |
| --- | --- | --- |
| `GET /` | `text/html; charset=utf-8` | `no-cache` |
| `GET /assets/<stem>.<digest>.js` | `text/javascript; charset=utf-8` | `public, max-age=31536000, immutable` |
| `GET /assets/<stem>_bg.<digest>.wasm` | `application/wasm` | `public, max-age=31536000, immutable` |

The digest is the first 16 hex characters of the file's SHA-256, so a new build gets a new URL. The host page names the current digests and is never cached. Every asset also sends `X-Content-Type-Options: nosniff`.

Proof: `melt/crates/melt-ui/tests/serve_assets.rs`, on real loopback sockets. Defeat run, 13 October 2026: serving the wasm as `text/plain` fails the content-type assertion.

Browser proof: `melt/crates/melt-ui/tests/browser_wasm.rs`. A real headless Chromium loads `GET /` from a `melt-http` server on loopback. The glue starts a hand-encoded wasm module with `WebAssembly.instantiateStreaming`, which accepts only `application/wasm`. The page then reports the outcome to a test route on the same server. The test finds Chromium through `CDP_CHROME_BIN`, which the CI image sets, or a Playwright build. It fails when it finds none and never skips. A second test serves the wasm as `text/plain` and asserts the browser refuses it. Defeat run, 19 October 2026: setting the asset's wasm content type to `text/plain` fails the browser test with `wasm-failed-TypeError`. This test launches the Chromium binary the CI image already carries for Platform. It is not the `anomaly::probe` Chromium journey, which is still pending.
