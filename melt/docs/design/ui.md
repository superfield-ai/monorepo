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
| `form` | `id`, `fields` (`id`, `label`, `kind`, `required`, `value`), `submit_label` |
| `file_input` | `id`, `label`, optional `accept` (media types) |
| `action_button` | `id`, `label`, optional `primary` (boolean, default false) |
| `tabs` | `id`, `tabs` (labels), `selected` (index) |
| `status` | `tone` (`neutral`, `info`, `success`, `warning`, `error`), `text` |

A view has exactly one primary action. `validate_primary_action` in `melt-ui` refuses a tree with none or with more than one `action_button` whose `primary` is true. The server runs it before it sends a screen. Reading a message does not run it, since a fragment may carry no primary action. Adding `primary` keeps wire version 1, because an absent `primary` reads as false and every earlier message stays valid.

A field `kind` is an object with a `type`: `{"type":"text"}`, `{"type":"select","options":[...]}` or `{"type":"date"}`. An absent `kind` means `text`, and a text kind is not written. A date value is `YYYY-MM-DD` or empty. A select value is empty or one of its options. A reader refuses an unknown field type, a select with no options or a value outside them, and a tabs node whose `selected` is not a tab.

## Version rule

The wire version stays 1 for changes a version 1 reader of this crate's history can still read. Adding the `tabs` and `status` kinds and the field `kind` is additive. Every earlier message stays valid because `kind` defaults to `text`. A reader that predates these kinds refuses them as unknown, which is the rule above. Nothing has shipped on version 1 yet, so no reader is affected. A change to the meaning of an existing field, or removing one, bumps the version.

## Renderer contract

A renderer draws the tree and keeps no state the server does not hold. It reports only the `id` of an action, a form with its field values, or a file input with its file. Sort and filter changes go back to the server, which sends a new tree.

Code: `melt/crates/melt-ui/src/wire.rs`. Proof: `melt/crates/melt-ui/tests/wire_model.rs`.
