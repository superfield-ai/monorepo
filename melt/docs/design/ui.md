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

`melt_ui::Assets` lives behind the `serve` Cargo feature, which is on by default and pulls in `melt-http`. A wasm app that only needs the wire types depends on `melt-ui` with `default-features = false`, so `melt-http` never enters its build. Nothing else in the workspace depends on `melt-ui` yet, so default-on keeps host builds and tests unchanged.

Proof: `melt/scripts/check-ui-wasm-probe.sh` builds `melt/crates/melt-ui/wasm-probe` for `wasm32-unknown-unknown` with default features off, and fails if `cargo tree` shows `melt-http`. The probe is its own Cargo workspace, so no other crate can turn `serve` on through feature unification. Its `--defeat` mode turns `serve` on and must fail. Defeat run, 19 October 2026: making `melt-http` an unconditional dependency of `melt-ui` fails the check. The script needs the wasm32 target, which the CI image lacks, so no gate runs it yet.

`melt_ui::Assets` mounts two routes on a `melt-http` router. No other server and no scripting language is involved.

| Route | Content type | Cache-Control |
| --- | --- | --- |
| `GET /` | `text/html; charset=utf-8` | `no-cache` |
| `GET /assets/<stem>.<digest>.js` | `text/javascript; charset=utf-8` | `public, max-age=31536000, immutable` |
| `GET /assets/<stem>_bg.<digest>.wasm` | `application/wasm` | `public, max-age=31536000, immutable` |

The digest is the first 16 hex characters of the file's SHA-256, so a new build gets a new URL. The host page names the current digests and is never cached. Every asset also sends `X-Content-Type-Options: nosniff`.

Proof: `melt/crates/melt-ui/tests/serve_assets.rs`, on real loopback sockets. Defeat run, 13 October 2026: serving the wasm as `text/plain` fails the content-type assertion. The Chromium journey (`anomaly::probe`) is not yet written, so no test loads the wasm in a browser.
