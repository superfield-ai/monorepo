# Task: add a document navigation surface

The application is a **collaborative Markdown editor** (a shared session where two
or more actors edit documents together). Its data structures live in
`tests/fixtures/` of this project:

- `baseline.json` — the current application spec (the editor + document list).
- `seed.json` — deterministic seed data: documents with Markdown bodies and a
  derived `headings` list per document.
- `nav-surface.json` — a reference of the surface this task should produce.

## What to build

Add a **document navigation surface** to the editor: an `outline` primitive bound
to the active document's real `Document.headings`, where selecting a heading
navigates the editor to it.

Hard requirements (the fabric enforces these — stay inside them):

- Emit a **domain spec as data only** — no code, no control flow, no inline data.
  Use only the whitelisted component vocabulary in `fabric/schema.json`.
- The navigation **binds to real data** (`Document.headings`) — never invent
  heading text inline (C4).
- Entries are **keyboard-operable** (focusable; activate on click and Enter/Space)
  with correct ARIA roles — accessibility is non-negotiable.
- The surface must work for **both** the desktop and the (separately-designed)
  mobile surface from the one spec (C12).

## Done means

A second actor in the same session sees the navigation surface appear (via shared
state), operates it (selects a heading; the editor navigates), and the resulting
nav state propagates back. Then publish the completed spec as this project's
version of record.
