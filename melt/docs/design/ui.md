# UI model and wire format

`melt-ui` builds a tree of typed nodes on the server for each request. It sends the tree as one JSON message. A renderer draws it. The first renderers are server-side HTML and wham.

## Message

```json
{ "version": 2, "root": { "kind": "screen", "title": "...", "children": [] } }
```

A reader refuses a `version` other than the one it knows. It refuses an unknown `kind` and an unknown shape. Nothing is ignored.

## Node kinds

Each node names its kind in the `kind` field. Containers hold `children`.

| kind | fields |
| --- | --- |
| `screen` | `title`, `children` |
| `section` | `title`, `children` |
| `table` | `id`, `columns` (`id`, `label`, `sortable`, `filterable`), `rows` (`id`, `cells`), optional `sort` (`column`, `dir`), `filters` (`column`, `value`) |
| `list` | `items` (`id`, `text`) |
| `timeline_entry` | `id`, `at`, `actor`, `title`, optional `detail` |
| `key_value` | `entries` (`label`, `value`) |
| `banner` | `tone` (`info`, `warning`, `error`), `text` |
| `form` | `id`, `fields` (`id`, `label`, `kind`, `required`, `value`), `submit_label` |
| `file_input` | `id`, `label`, optional `accept` (media types) |
| `action_button` | `id`, `label`, optional `primary` (boolean, default false) |
| `tabs` | `id`, `tabs` (labels), `selected` (index) |
| `status` | `tone` (`neutral`, `info`, `success`, `warning`, `error`), `text` |

A view has exactly one primary action. `validate_primary_action` in `melt-ui` refuses a tree with none or with more than one `action_button` whose `primary` is true. The server runs it before it sends a screen. Reading a message does not run it, since a fragment may carry no primary action. Adding `primary` keeps wire version 1, because an absent `primary` reads as false and every earlier message stays valid.

A field `kind` is an object with a `type`: `{"type":"text"}`, `{"type":"select","options":[...]}` or `{"type":"date"}`. An absent `kind` means `text`, and a text kind is not written. A date value is `YYYY-MM-DD` or empty. A select value is empty or one of its options. A reader refuses an unknown field type, a select with no options or a value outside them, and a tabs node whose `selected` is not a tab.

Every table row and every list item carries a stable `id`. The id names the row or item whatever the sort, filter, or display order, so a client opens a case by id. A reader refuses a row or item without an id, with an empty id, or with an id repeated inside its table or list. The old shapes (`rows` as arrays of strings, `items` as strings) are refused.

Every `timeline_entry` carries a stable `id` too. A timeline is the `timeline_entry` siblings of one parent `screen` or `section`. Ids must be non-empty and unique among those siblings. The same id under a different parent is allowed. A reader refuses a missing, empty, or repeated id. This stays within wire version 2 because version 2 has not shipped.

A view has exactly one primary action. `validate_primary_action` in `melt-ui` refuses a tree with none or with more than one `action_button` whose `primary` is true. The server runs it before it sends a screen. Reading a message does not run it, since a fragment may carry no primary action.

## Version rule

Row and list item ids are a breaking change, so the wire version is 2. Rows were arrays of strings and items were strings. A version 1 reader cannot read the object shape, and a version 2 reader refuses the string shape. A consumer built against melt-ui 885ac76 reads version 1 and must move to `Row` and `ListItem`.

The wire version stays unchanged for changes a version 1 reader of this crate's history can still read. Adding the `tabs` and `status` kinds and the field `kind` is additive. Adding `primary` on `action_button` is also additive. Every earlier message stays valid because `kind` defaults to `text` and `primary` defaults to false. A reader that predates these kinds refuses them as unknown, which is the rule above. A change to the meaning of an existing field, or removing one, bumps the version.

## Renderer contract

A renderer draws the tree and keeps no state the server does not hold. It reports only the `id` of an action, a form with its field values, or a file input with its file. Sort and filter changes go back to the server, which sends a new tree.

Code: `melt/crates/melt-ui/src/wire.rs`. Proof: `melt/crates/melt-ui/tests/wire_model.rs`.

## HTML renderer

`melt_ui::render_html` draws a message as script-free HTML. It escapes every text value. It is the renderer for any shape the wham adapter refuses. Proof: `melt/crates/melt-ui/src/html.rs`, and `melt/examples/wham-demo/tests/adapter.rs`, which draws one message through both renderers.

## Read-only board

`melt_ui::read_only_page::ReadOnlyBoard` accepts one Chord `runtimeVersion` 1 spec as a board and draws it as a message for `render_html`. It is for a host that lets an agent show a person what it is doing. Platform's forge is the one consumer (forge prototype plan, decision 22). It compiles, and it ran on the development host's demo with no test.

- **What it accepts.** One `stack` whose children hold no children. The children are `heading`, `text`, `badge`, `key-value`, `list`, `timeline` and `data-table`. The first is a heading. The limits are 40 nodes, 12 headings and 8 columns.
- **What it refuses.** Every action, capability, session and view. Any role but one `reader` that holds nothing. Any prop outside the few each component takes. A binding to an entity or a field the host did not name. A mobile surface that differs from desktop. A refusal names the rule, the JSON path, what was found and what is allowed. The pinned validator names a kind of mistake and no place, so the two usual mistakes are named first: `entities` that is not a list, and a component outside the set.
- **What it binds to.** `BoardEntry`, the entries an agent posts, by topic, and the entities the host passes in. The host fills the rows. Melt reads no data.
- **What it draws.** A `screen` with `section`, `banner`, `status`, `key_value`, `list`, `timeline_entry` and `table` nodes. At most 50 rows a component, with a line that says how many more there are. A cell is cut to 72 characters. `control_in` then checks that the drawn tree holds no form, file input, action button or tabs.
- **What the host owns.** The frame around the board, the page's policy header, storage, and who may publish. Proof: `melt/crates/melt-ui/src/read_only_page/board.rs`. No test covers it.

## Wham adapter

`melt/examples/wham-demo` adapts a message to wham's models (`FormSchema`, `TableModel`, `KeyValueEntry`, `TimelineEntry`, `FileInputModel`) and draws them through wham's `Ui`. It changes nothing in wham. `Demo::toggle` switches the same message between the HTML renderer and wham. The headless test `melt/examples/wham-demo/tests/adapter.rs` builds the scene with wham's `Session` and checks the labels, values and actions. It needs no browser, so `scripts/ci-gates.sh ci` runs it. It is not a Chromium journey, and no browser build of the demo exists yet.

The adapter takes the set of action ids the server offered the viewer.

### Shapes wham cannot express

Each row names the HTML fallback. A refusal returns an `AdaptError`, and `Demo` keeps the HTML view for the page.

| Wire shape | What wham does | HTML fallback |
| --- | --- | --- |
| A disabled or unprivileged action: an `action_button` or `form` whose id the viewer was not offered | Wham's `button` has no disabled state. The adapter refuses the whole message with `UnprivilegedAction` and draws no control. The wire has no disabled flag, because the server prunes such actions. | The HTML renderer draws what the server sent. The server must prune the action. |
| `action_button.primary` | Wham buttons have one look. The primary emphasis is dropped. | `class="primary"` on the button. |
| Row, list item, and timeline entry `id` | Wham rows, items, and entries carry no id. The adapter keeps table row ids beside the model and reports `RowActivated` by id. List item and timeline entry ids are dropped, and neither widget reports a selection. | `data-row-id` and `data-id` attributes. |
| A `screen` inside another node | Wham draws one page. The adapter refuses it with `NestedScreen`. | A nested `main` with a heading. |
| `form` select value held by the server | Wham's `select` binds to a string, not to the form model. The adapter holds that string beside the form. It still submits with the form. | A `select` with the option marked `selected`. |
| `timeline_entry` siblings split by other nodes | Consecutive entries become one wham timeline. Entries split by another node become separate timelines. | One `article` per entry, in order. |
| `section` title | Wham draws the title as a label and opens an accessibility region. It has no visual section frame. | A `section` with a heading. |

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

Proof: `melt/crates/melt-ui/tests/serve_assets.rs`, on real loopback sockets. Defeat run, 13 October 2026: serving the wasm as `text/plain` fails the content-type assertion.

Browser proof: `melt/crates/melt-ui/tests/browser_wasm.rs`. A real headless Chromium loads `GET /` from a `melt-http` server on loopback. The glue starts a hand-encoded wasm module with `WebAssembly.instantiateStreaming`, which accepts only `application/wasm`. The page then reports the outcome to a test route on the same server. The test finds Chromium through `CDP_CHROME_BIN`, which the CI image sets, or a Playwright build. It fails when it finds none and never skips. A second test serves the wasm as `text/plain` and asserts the browser refuses it. Defeat run, 19 October 2026: setting the asset's wasm content type to `text/plain` fails the browser test with `wasm-failed-TypeError`. This test launches the Chromium binary the CI image already carries for Platform. It is not the `anomaly::probe` Chromium journey, which is still pending.

## Client telemetry

A Melt page reports its own health with one module, `crates/melt-telemetry/assets/melt-telemetry.js`. Include it with `<script type="module" src="/telemetry/melt-telemetry.js"></script>`. It is plain JavaScript with no build step, no import, and no vendor SDK. The app serves it by mounting `melt_telemetry::client::ClientTelemetry` on its router.

What it sends, as OTLP/HTTP JSON to `POST /telemetry/v1/traces` on the same origin:

- `browser.page_load`: one root span per page, with the navigation type.
- `browser.navigation`: a history or hash change inside the page.
- `browser.api_call`: every same-origin `fetch`. The module adds a W3C `traceparent` header whose span id is the API span, so the server span of that call has the same trace id and takes the browser span as its parent. One trace then holds the page, the API call, and the server work.
- `browser.error`: an uncaught error or an unhandled promise rejection, with `exception.type` and `exception.message`.

What the endpoint does, because the browser is not trusted:

- The session decides the tenant and the principal. The app passes a resolver to `mount`. An unknown session gets 401. The body's resource, tenant, and any attribute outside `ALLOWED_ATTRIBUTES` are dropped. The principal appears only as the salted `enduser.pseudo.id`. The tenant is the receiver credential the forward uses.
- It reads at most 64 KiB (413 above that), keeps at most 64 spans of 16 attributes each, and limits each principal with a token bucket (429).
- It scrubs the span name, the status message, and every attribute value with `scrub_str` before it forwards, and `url.path` carries no query string from the module.
- It forwards the rebuilt body to the anomaly receiver, which stores it in `episodes` under the same scrub, validation, and retention as server spans. A receiver on plain http must be on loopback.

Not built: the wham canvas renderer does not load this module, a `sendBeacon` fallback for browsers without `keepalive`, and sampling.

