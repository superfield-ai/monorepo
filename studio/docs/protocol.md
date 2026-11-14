# The Superfield UI Protocol

**Status:** Draft normative specification.
**Names:** The protocol is **Chord**; its reference conformance harness is **Vamp**
(formerly *the testkit*, `testkit/`). Both are developed by **Superfield** (the
company). The normative artifacts live under `chord/` — `chord/schema.json` and
`chord/capabilities.json`. ("The Superfield UI Protocol" remains the descriptive
long-form title of this document.)
**Reference implementation:** `chord-client-js/` (client half) + `server/` (authoritative
session core). The Lit client it supersedes, formerly at `fabric/`, was retired in #74.
**Normative artifact:** `chord/schema.json` (JSON Schema 2020-12).

---

## 1. Status and scope

This document is the **normative specification** of the Superfield UI protocol: a
protocol for generative and server-driven user interfaces. It defines a wire
contract and a conformance model, not a codebase. The relationship of this
protocol to `chord-client-js/` is analogous to the relationship of the Language Server
Protocol or the Model Context Protocol to any one of their servers: the protocol
is the contract, and every implementation — the reference included — conforms
to it.

- `chord-client-js/` (browser runtime; component registry, validator, and store live in
  `chord-runtime-js/`) and `server/` (authoritative session hub) are **the reference
  implementation**. They are
  normative only insofar as they realize this specification; where the two
  disagree, the specification and `chord/schema.json` govern.
- The protocol is **language-neutral**. Any conformant client, in any language or
  runtime — web, WebAssembly, native mobile, server-side — is a first-class
  participant. The reference implementation happens to be JavaScript; the
  protocol is not.
- This document uses the key words **MUST**, **MUST NOT**, **SHOULD**,
  **SHOULD NOT**, and **MAY** as defined in RFC 2119. They apply to *conformant
  clients and servers*, not to the reference implementation's internal structure.

Where the current repository under-specifies a surface, this document marks it
**(experimental / under-specified)** rather than inventing a contract.

## 2. Model — a bidirectional protocol

The protocol is **bidirectional**. It carries two channels between a producer
(typically an agent, or a human via the developer shell) and a rendering client:

1. **Downstream — the render channel (server-driven UI).** A *domain spec* (JSON;
   §3) travels over the wire and a client renders it. The vocabulary is bounded
   (§3.4), configuration carries no logic (C2), and data is bound by path, never
   inlined (C4).

2. **Upstream — the observation channel.** The client reports back evidence of
   effect: state snapshots, the results of actions and capability invocations,
   diagnostics, and surface-class attachments such as DOM shape and screenshot
   pixels (§6). This upstream channel is what makes the protocol agent-native as
   a matter of design: a producer can close the loop between what it intended
   and what was observed.

```
        producer (agent / human-in-shell)
                 │                ▲
   downstream    │                │   upstream
   RENDER        │                │   OBSERVATION
   (domain spec) ▼                │   (dom, pixels,
                 │                │    diagnostics,
                 │                │    action results)
        ┌────────┴────────────────┴────────┐
        │   authoritative server (§8)      │
        │   sole authority boundary (C6)   │
        └────────┬────────────────┬────────┘
                 ▼                │
        conformant rendering client(s)
        (web / wasm / mobile / native)
```

A conformant client MUST support the downstream channel (it MUST render specs). A
client that participates in agent-facing or test-time workflows MUST additionally
support the upstream observation channel (§6). A pure runtime client MAY implement
downstream only (§13, the runtime profile).

## 3. The domain spec wire format (normative)

The unit of the downstream channel is the **domain spec**: a single JSON document
describing a *domain model*, not a UI tree (C1). The machine-checkable definition
is `chord/schema.json`, expressed as **JSON Schema draft 2020-12**. That schema
is the normative artifact of this section; the prose below is a conformance guide
to it. A conformant client MUST accept exactly the documents that schema accepts
and MUST reject the rest (§5).

### 3.1 Top-level shape

A spec is a JSON object. It **MUST** provide `name`, `runtimeVersion`,
`entities`, and `surfaces`. It **MAY** provide `session`, `views`, `actions`, and
`roles`. `additionalProperties` is `false` at the top level and throughout: an
unrecognized top-level key **MUST** cause rejection.

| Key | Required | Meaning |
|-----|----------|---------|
| `name` | MUST | Non-empty string; the application name. |
| `runtimeVersion` | MUST | Compatibility manifest (§12); enum `"1"`. |
| `entities` | MUST | Array (min 1) of entity definitions — the nouns / data shapes. |
| `surfaces` | MUST | Object with required `desktop`, optional `mobile` — the component trees. |
| `session` | MAY | Session model (shared/document). |
| `views` | MAY | Named view descriptors (editor/list/detail/form/preview). |
| `actions` | MAY | Array of verbs binding names to capabilities. |
| `roles` | MAY | Map of role name → array of permitted view/action names. |

### 3.2 Entities, session, views, actions, roles

- **`entities`** — each entity has an `identifier` `name` and a non-empty `fields`
  array. A field has a `name` (`identifier`) and a `type` drawn from the closed
  `fieldType` enum: `id`, `text`, `markdown`, `number`, `date`, `enum`, `list`. A
  field **MAY** carry `required` (boolean), `options` (non-empty string array, for
  `enum`), and `of` (element `fieldType`, for `list`). `additionalProperties` is
  `false`.
- **`session`** — object requiring `shared` (boolean) and `model` (enum, currently
  only `"document"`). Describes multi-actor live state.
- **`views`** — a map of name → view. A view requires `type`
  (`editor`|`list`|`detail`|`form`|`preview`) and **MAY** carry `entity`
  (`identifier`), `fields` (string array), `columns` (string array), and
  `rowAction` (an `actionRef`).
- **`actions`** — each action requires `name` (`identifier`) and `capability`
  (§7), and **MAY** carry `entity`. Actions are the only place logic is named
  (C2): a spec expresses "there is a *save* verb bound to `entity.save`", never
  the code that saves.
- **`roles`** — a map of role name → array of view/action names that role may
  reach. Roles are advisory to the client and **authoritative on the server**
  (C6, §8): the client MUST NOT treat a role listing as a grant of authority.

### 3.3 Surface nodes, binding, and keys

`surfaces.desktop` (required) and `surfaces.mobile` (optional) are each a **node**
tree. A node requires `component` and **MAY** carry `props`, `bind`, `action`, and
`children` (array of nodes). `additionalProperties` is `false`.

- **`component`** — MUST be a member of the `componentName` enum (§3.4). An unknown
  component **MUST NOT** be rendered as itself (C3): see §5.
- **`bind`** (`bindPath`) — a dotted path (`^[A-Za-z_][A-Za-z0-9_]*(\.[A-Za-z_][A-Za-z0-9_]*)*$`)
  into session state / entity data, e.g. `Document.body`, `session.documents`,
  `Document.headings`. The binding engine resolves it against **real** data from
  the store. A node **MUST NOT** carry literal data values (C4); an unresolvable
  path **MUST** surface a `missing-binding` diagnostic (§5).
- **`action`** — an `actionRef` (`^[A-Za-z_][A-Za-z0-9_]*$`) naming an entry in the
  spec's `actions`.
- **`props`** — an object whose *keys* MUST satisfy `safeKey` and whose *values*
  are restricted to string, number, boolean, or arrays of those scalars. `safeKey`
  **forbids** the control-flow / logic vocabulary: `if`, `cond`, `condition`,
  `loop`, `for`, `each`, `while`, `when`, `then`, `else`, `switch`, `case`,
  `expr`, `expression`, `script`, `eval`, `compute`, `fn`, `exec`. A prop object
  carrying any of these keys **MUST** be rejected (C2).
- Additionally, a node object itself **MUST NOT** carry any of those logic keys as
  top-level members: the schema encodes an explicit `not`/`anyOf` guard so that
  `{ "if": ... }`, `{ "loop": ... }`, `{ "expr": ... }`, etc. on a node are
  rejected. There is no control flow anywhere in a spec (C1/C2).

### 3.4 Component vocabulary — the bounded primitive registry

`componentName` is a **closed enum**: the bounded primitive registry (C3). A
conformant client MUST recognize exactly these names and MUST render an unknown
name as a safe placeholder (§5), never as a blank box or crash. The registry has
**19** primitives:

```
container, stack, grid, text, heading, badge, key-value, list, data-table,
form, field, markdown-editor, markdown-preview, outline, tree, timeline,
chart, action, placeholder
```

Semantic notes for conformant implementations:

- Several primitives are **polymorphic** — they accept arbitrary bound data
  shapes: `data-table`, `outline` (navigation over headings/documents), `chart`
  (infers axes), `key-value`.
- `form` is schema-driven from an entity; `field` is a single input.
- Every primitive **MUST** be keyboard-operable and set correct ARIA roles.
  Accessibility is a conformance requirement, not a quality nicety: e.g. `outline`
  entries MUST be real focusable controls whose `rowAction` fires on both click
  and Enter/Space.
- `placeholder` is the **safe fallback** a client renders for an unknown component
  (C3/C9). It MUST show the node kind and diagnostic and MUST NOT crash.
- The **polymorphic default fallback** for a failed generative surface is
  `data-table` (or `key-value`), rendering the raw bound data (C9).

The registry is a closed enum of exactly **19** primitives in protocol version 1.
Extending the vocabulary is a *protocol version* change (§12), not a per-spec
liberty: a spec cannot introduce a new component name.

Provenance note: the v1 enum was extracted from the baseline example — hence the
presence of `markdown-editor`/`markdown-preview` at protocol level and a
`session.model` limited to `"document"` (§3.2). The enum is expected to grow by
versioned revision, informed by a survey of target application archetypes (see
the PRD's open questions). A namespaced extension mechanism (vendor or
per-deployment component namespaces) is an open design question; until one is
designed, extending the enum remains a protocol-version change.

## 4. Conformance constraints C1–C16 (normative)

These constraints are normative conformance requirements. Their identifiers are
stable and are referenced throughout this document and by the conformance suite
(§10). A conformant client or server **MUST** satisfy every constraint applicable
to the surface it implements.

| ID | Constraint |
|----|------------|
| **C1** | A spec is a **domain model, not a UI tree**: no UI-tree control flow. |
| **C2** | **Logic lives only in named capabilities** — no conditionals, loops, expressions, or scripts in a spec. |
| **C3** | **Bounded vocabulary + safe placeholder**: only whitelisted primitives (§3.4); unknown → `placeholder`, never a crash/blank box. |
| **C4** | **Bind to real data, never inline values**: a node's data arrives by `bind` path resolved against the store. |
| **C5** | **Untrusted spec**: a spec is schema-validated and capability-bound; **no raw HTML, no `eval`**. |
| **C6** | **The server is the sole authority**: roles are enforced server-side, **frozen from the seeding baseline**; side-channel intents never mutate authoritative state. |
| **C7** | **Compatibility manifest**: `runtimeVersion` is checked against the client (§12). |
| **C8** | **Executed-assertion grading**: completeness is proven by executed cross-actor assertions, never by "the spec loaded" (§10). |
| **C9** | **Validate → repair → polymorphic fallback**: never a blank box; degrade to `data-table`/`key-value` on the raw bound data. |
| **C10** | **Memoize identical intent**: an identical generative intent MAY be served from cache. |
| **C11** | **Offline is read-only**: render the last `state` from cache; no offline write/merge. |
| **C12** | **One spec contract across desktop + mobile surfaces**: a separately-designed layout, the same model. |
| **C13** | The Operator Console **uses the same fabric, with no bypass**. |
| **C14** | **Live watch is observe-only**: it carries no authority; a privileged role is token-gated, otherwise **downgraded to `watch`**. |
| **C15** | A **published version is a git-tracked fixture**, written only on explicit completion. |
| **C16** | **Project layout**: server-driven-UI data structures live in `<project>/tests/fixtures/`; the vocabulary is framework-level (`chord/schema.json`). |

C1–C4 are the load-bearing shape constraints and are enforced structurally by
`chord/schema.json` (§3). C5–C16 span validation (§5), authority (§7, §8),
degradation (§5), and conformance (§10). C13, C15, and C16 constrain the
developer/tooling profile (§13) rather than the wire itself.

## 5. Validation (normative)

A conformant client **MUST** validate every spec it receives before rendering it,
and **MUST** reject or degrade — never crash and never render untrusted content
verbatim (C5).

- The **schema is the normative artifact**. `chord/schema.json` is the single
  machine-checkable definition of a well-formed spec. Conformance is defined by
  the schema plus the constraint checklist (§4), not by any implementation.
- The **validator is one implementation, not the contract**. `chord-runtime-js/validator.js`
  is the **reference validator**: a pure, deterministic, isomorphic (browser and
  Node, no I/O) function. Its shape is:

  ```
  validateSpec(spec, { schema, registry }) -> { ok: boolean, diagnostics: Diagnostic[] }
  Diagnostic = { kind, message, path }
  kind ∈ "schema" | "unknown-component" | "unknown-capability"
       | "missing-binding" | "version-skew"
  ```

  A client in another language MUST produce equivalent accept/reject verdicts and
  SHOULD produce diagnostics of the same `kind` vocabulary, but is not required to
  reuse this code.
- **Diagnostic kinds** are part of the observable contract (they flow upstream,
  §6): `schema` (structural schema failure), `unknown-component` (C3),
  `unknown-capability` (§7), `missing-binding` (C4, unresolvable `bind`),
  `version-skew` (C7).
- **Degradation is mandatory (C9).** On an invalid spec a conformant client MUST
  attempt the sequence *validate → one repair attempt → polymorphic default
  fallback*. An unknown component MUST render as `placeholder` (C3); a wholesale
  failure MUST fall back to `data-table`/`key-value` on the raw bound data. A
  blank box or crash is a conformance failure.
- The validator is used by **both** the runtime (for self-heal/fallback) and the
  conformance gates (§10); it performs no I/O and MUST be deterministic.

## 6. The observation channel (normative upstream format)

The observation channel is the upstream half of the protocol (§2). Its governing
principle is renderer-agnostic: an **observation is evidence of effect**. Aligned
with C8, an effect is proven only by independently observed state change — never
by an action returning, and never by any client's self-report of success.

### 6.1 The abstract observation

A conformant client that participates in agent-facing or test-time workflows
**MUST** be able to report, on request, a structured **observation** comprising:

- a **state snapshot** — the client's view of session/entity state;
- **capability and action results** — the observed consequences of invoked
  actions (§7);
- **validator diagnostics** — the `{ kind, message, path }` array (§5) plus any
  captured runtime errors;
- **surface-class attachments** — evidence specific to the client's rendering
  surface, defined per surface-class profile below.

A non-pixel client (native, headless, or an agent consumer, §13) satisfies the
observation requirement through its surface-class equivalents; it is not required
to produce a DOM or pixels it does not have.

### 6.2 The web surface-class profile

For clients rendering to a web surface, the reference capture
(`vamp/capture.ts`) and screencast (`vamp/screencast.ts`) define the
attachment shape, described here independently of any JS API:

| Member | Requirement | Meaning |
|--------|-------------|---------|
| `dom` | MUST | Structural snapshot of the rendered tree (the reference uses `document.documentElement.outerHTML`). Consumers assert on the presence/shape of mounted primitives (e.g. an `outline` after a spec change). |
| `axTree` | SHOULD | Accessibility tree (role/label structure) for a11y and keyboard-operability grading; `null` if unavailable. |
| `screenshot` | SHOULD | Pixel capture of the rendered page at a pinned viewport (the reference emits a PNG buffer). This is the "what a human sees" rung (§9). |
| `console` | MUST | Buffer of console/log entries (`{ type, text, location? }`), captured from before first load so first-paint errors are included. |
| `diagnostics` | MUST | The validator diagnostics (§5) plus any captured runtime errors — the array of `{ kind, message, path }`. |

The reference publishes runtime diagnostics under a known window seam
(`__SF_DIAGNOSTICS__`); a client in another runtime MUST expose the equivalent
structured diagnostics through its own capture path.

Additional upstream report (web profile):

- **Live pixel stream (telemetry).** A client MAY stream JPEG frames of the
  rendered page as a continuous observation (the reference uses CDP
  `Page.startScreencast`, quality/frame-rate tunable, each frame ACKed for
  backpressure). On the transport this is the `frame` telemetry frame (§8), sent
  to `watch`-role clients only.

### 6.3 Determinism and effect evidence (all surface classes)

- **Action / capability results.** When a producer invokes an action (§7) or
  drives the UI, the resulting authoritative **state** change is itself observable
  downstream (a fresh `state` broadcast, §8) and via a subsequent observation.
  Completeness is proven by observing the state change, not by the action
  returning (C8).
- An observation MUST NOT issue its own network fetches; it MUST reflect the
  deterministic seed data already loaded (so golden vectors, §10, are
  reproducible).

## 7. Capabilities and authority

Actions in a spec bind a *name* to a **capability** (§3.2). A capability is a
dotted token matching `^[a-z][a-zA-Z0-9]*\.[a-z][a-zA-Z0-9]*$` — e.g.
`entity.save`, `studio.steer`, `studio.publish` (see the baseline spec).
Capabilities, not code, are what a spec is permitted to reference (C2/C5).

- **The capability registry is normative today and machine-checkable
  (`chord/capabilities.json`).** The repository ships a pure-JSON registry
  artifact, `chord/capabilities.json`, that enumerates every capability token
  with its `effect`, its `requiredAuthority`, and a `privileged` flag. It is
  versioned (`registryVersion`) and served alongside `chord/schema.json` under
  the `/chord` static root, so an independent client in any language can
  `GET /chord/capabilities.json`, parse it with a plain JSON parser, and agree on
  capability semantics: `entity.save` means the same effect everywhere, and
  everyone agrees the server owns it. `chord-runtime-js/registry.js` keeps its `CAPABILITIES`
  whitelist as the artifact's isomorphic mirror (kept in exact sync by a
  set-equality test, not a runtime import, so the validator stays import-free and
  isomorphic), so the `unknown-capability` diagnostic (§5) is now defined against
  the normative registry rather than a per-app convention. The studio token gate
  (`GATED_CAPABILITIES`), the intent-capability matrix (`INTENT_CAPABILITY`), and
  the wire-op capability map (`OP_CAPABILITY`) are provably consistent with the
  same artifact. Adding a capability is one reviewed registry entry plus its server
  implementation. The registry is **descriptive**: it declares which authority a
  capability requires; it never *grants* authority — the server remains the sole
  authority boundary (C6, below).
- **The authority boundary IS normative today (C6).** A capability is *invoked*
  by a client but *effected* only by the authoritative server. The client MUST
  NOT perform a capability's effect locally; it emits an intent and the server,
  which enforces `roles` frozen from the seeding baseline, applies or denies it
  (§8). A spec's `roles` cannot widen server-side authority. This boundary does
  not wait on the registry: it binds every conformant client and server now.

## 8. The transport / frame protocol

The transport is **JSON text frames over a WebSocket** (`/ws`) between the
authoritative server and its clients. The server holds the truth; clients send
intents; the server broadcasts state. Two invariants govern the whole transport:

1. **Every frame is decoded as DATA, never code** (C5). No frame is ever
   evaluated.
2. **Identity is server-stamped** (C6/C14). A frame's `session` / `actor` / `role`
   identity is assigned by the server at join. A client **MUST NOT** be able to
   assert its own authority; the server stamps it.

The protocol is **additive**: it splits into **framework frames** (the
authoritative session core) and **studio frames** (an additive tooling extension).
The framework half is the stable base; studio frames never mutate authoritative
state and never broadcast `state`. There is exactly **one** session
implementation: "live", "preview", and "checkpoint" are the same session differing
only in which version-of-record `seed`s them, and `authority` is always frozen
from the seeding baseline (C6).

### 8.1 Framework frames

```jsonc
// client -> server
{ "t": "join",    "session": "s1", "actor": "A", "role": "editor",
                  "seed": "baseline", "token": "<per-session token>" }
{ "t": "join",    "session": "s1", "actor": "agent-1", "role": "editor",
                  "vouch": "<one-time vouch secret>" }   // the studio's own agent (§8.3)
{ "t": "join",    "session": "s1", "actor": "watch-1", "role": "watch" }
{ "t": "doc-op",  "session": "s1", "docId": "d1", "patch": { "body": "..." } }
{ "t": "spec-op", "session": "s1", "spec": { /* full spec */ } }
{ "t": "nav",     "session": "s1", "docId": "d1", "headingId": "h2" }

// server -> client (broadcast to every actor in the session)
{ "t": "state",  "session": "s1", "spec": {...}, "documents": [...],
                 "nav": {...}, "presence": ["A","B"] }
{ "t": "denied", "reason": "..." }   // role lacked the capability (C6)
{ "t": "error",  "reason": "..." }   // malformed / unprocessable frame
```

- On `join` the server seeds the session from the named version of record (`seed`,
  default `"baseline"`) and replies with a full `state`. `token` gates a
  privileged role (§8.3).
- Every mutating op (`doc-op`, `spec-op`, `nav`) is applied to authoritative state
  and then a fresh `state` is broadcast to **all** actors. This broadcast is what
  makes one actor's `spec-op` (e.g. adding a navigation surface) appear for
  another actor who never received the spec directly.
- The server enforces `roles` (C6): a `doc-op`/`spec-op` from a role lacking the
  capability is rejected with `denied`. The spec/UI can never widen this.
- **`watch` role (C14):** observe-only, excluded from `presence`, no authority. A
  privileged claim on a tokened session *without* the token is **downgraded to
  `watch`** (§8.3), not rejected.

### 8.2 Studio frames (additive tooling extension)

Purely additive. None is a framework op; none mutates authoritative state or
broadcasts `state`.

```jsonc
// server -> client: OUTBOUND TELEMETRY (server-originated, never an op)
{ "t": "frame",        "session": "s1", "data": "data:image/jpeg;base64,..." } // screencast; watch-role only
{ "t": "agent-stream", "session": "s1", "kind": "cot|token", "text": "..." }   // agent CoT/tokens; all watchers
{ "t": "agent-log",    "session": "s1", "level": "...", "text": "..." }        // structured agent/driver log
{ "t": "chat-mirror",  "session": "s1", "actor": "A", "text": "...", "at": 1700000000000 } // non-authoritative mirror of a recorded chat intent; EXACTLY { t, session, actor, text, at }

// client -> server: READ-ONLY QUERIES (pre-join; no session membership)
{ "t": "list-sessions" }                                           // -> { "t": "session-list",    "sessions": [...] }
{ "t": "list-checkpoints", "project": "examples/markdown-editor" } // -> { "t": "checkpoint-list", "checkpoints": [{ "name", "mtime", "bytes" }, ...] }

// client -> server: SIDE-CHANNEL INTENTS (token-gated; NEVER mutate / NEVER broadcast state)
{ "t": "chat",     "session": "s1", "text": "..." }
{ "t": "annotate", "session": "s1", "target": "<dom ref>", "text": "..." }
{ "t": "steer",    "session": "s1", "text": "..." }
{ "t": "commit",   "session": "s1" }                               // operator-gated: EMITS a commit intent only
{ "t": "fork",     "session": "s1", "from": "<checkpoint name>" }  // operator-gated (studio.publish)

// server -> client: DIRECT REPLY to the requesting operator ONLY (never broadcast)
{ "t": "session-forked", "session": "s2", "seed": "<checkpoint name>", "token": "<new session secret>" }
```

Normative properties of the studio frames:

- **`commit` is operator-gated and only emits an intent.** The developer shell
  performs the publish; the **server never writes fixtures** (C15).
- **`chat` / `annotate` / `steer` / `commit` are token-gated and C6-safe.** They
  reach the agent/operator side-channel, never the authoritative
  `spec`/`doc`/`nav` plane. The only state mutators remain `spec-op`/`doc-op`,
  gated against the frozen baseline floor.
- **`chat-mirror` is server-originated and non-authoritative.** It mirrors each
  recorded `chat` intent (the operator's line and the agent's reply) to every
  joined client, carrying **exactly** `{ t, session, actor, text, at }` and
  nothing else. It flows through the same broadcast-to-clients primitive that
  **hard-refuses an authoritative `state` frame (C6)**: a mirror can never become
  a state-mutation path.
- **`fork` is operator-gated (`studio.publish`); a watcher can never fork.** It
  only *requests* a fork; the server mints the new session and its token
  synchronously (no unauthenticated privileged-join window).
- **`session-forked` replies only to the requesting operator — never a
  broadcast.** Its `token` is the new session's **secret** operator token; the
  operator UI carries it in the parent shell URL only, never into the embedded
  viewer (C6). The forked session is a normal seeded session created after boot,
  reusing the same containment-guarded seed plumbing as a join `seed`, with a loud
  baseline fallback on miss and the baseline authority floor regardless of seed
  (C6). No second authoritative write path is introduced.
- **`checkpoint-list` entries carry `{ name, mtime, bytes }`.** `name` is the
  fixture stem; `mtime` its last-modified time (ms epoch); `bytes` its on-disk
  size. `mtime`/`bytes` are additive and numeric; clients that read only `name`
  keep working (backward-tolerant). Additive fields are the versioning
  convention (§12).
- **Session model.** `model: "document"` + `shared: true` only. Offline renders
  the last `state` from cache (read-only, C11); no offline write/merge.

### 8.3 Token gating and privilege downgrade

The server mints a **per-session token** that gates the privileged (editor /
operator) role. An unauthenticated privileged claim on a tokened session is
**downgraded to `watch`** at join, never rejected — observers still observe (C14).
A privileged agent authenticates with a one-time **vouch secret** the server mints per
connection (`vouch` on the join frame): the server keeps only its hash, compares in constant
time, and spends it on first use, so the token need not ride in the agent's argv. An actor
name is never a credential, because it is broadcast in `presence` and in the pre-join
`session-list`. The token is not carried in a URL query: browser clients read it from the URL
fragment (`#token=`). Both WebSocket servers refuse an upgrade whose `Origin` header is
present and is not their own host (HTTP 403); a client that sends no `Origin` is let through. The WS role gate is a network-exposure
control, **not** the trust boundary for hostile input; that boundary is the agent
subprocess (§8.4).

### 8.4 Untrusted input note

Any text arriving over the wire (a prompt, a `steer`, an `annotate`, a document
body) is untrusted. In the reference deployment such text is folded into a single
delimited **data-only** block before it reaches any model; the delimiting is the
mitigation relied on, not the WS role gate. Network exposure is contained by
binding loopback by default and by the per-session token (§13).

### 8.5 The MCP profile (stdio)

The **MCP profile** (`studio/mcp-server.ts`, §13) is an additive, agent-facing
*second transport* onto the same authoritative hub — a Model Context Protocol
server that lets an off-the-shelf MCP-capable agent list/read the context ladder
(§9) and drive the app with no bespoke glue and **no API key** (Decision 7). It is
a **studio tooling** surface: it composes onto the framework hub and opens **no
second write path** — every mutating tool routes through the same authority-gated
session path (`hub.route` → `Session.handle`, C6) the browser store uses.

- **Transport.** Hand-rolled, minimal, **newline-delimited JSON-RPC 2.0** over a
  byte stream (stdin/stdout) — *not* `@modelcontextprotocol/sdk`, and **no new
  runtime dependency** (Node built-ins only). Loopback/stdio only (§8.4); no
  network is opened. Methods: `initialize`, `resources/list`, `resources/read`,
  `tools/list`, `tools/call`.
- **Resources (rung 3–4 read resources, §9).**

  | URI | Rung | Contents |
  |-----|------|----------|
  | `superfield://ladder/rung3/schema` | 3 — schema rules | `chord/schema.json` (what is legal). |
  | `superfield://ladder/rung4/spec` | 4 — spec | the bound session's active domain spec (what is). |

  Rungs 5–6 (DOM/screenshot) are the §6.2 web surface-class profile and are **not**
  exposed by this profile (deferred).
- **Tools.**

  | Tool | Effect | Authority |
  |------|--------|-----------|
  | `emit-spec` | replace the active spec (a `spec-op`) | routed through the gated path; needs `entity.save` (C6). |
  | `apply-action` | invoke a declared action (v1: an `entity.save` doc-op, `target = { docId, patch }`) | routed through the gated path; needs the action's capability (C6). |
  | `observe` | return the §6.1 abstract observation (state snapshot + capability results + validator diagnostics) with §6.3 state-transition evidence — no §6.2 DOM/pixels | read-only. |

- **Trust boundary (identity is server-stamped, §8.2/§8.3).** The studio injects the
  per-session operator token into the spawned server process; it is held **in-process**
  and presented **once at the authority-gated join** — it is **never** a tool-call
  argument (that would leak the secret into transcripts and let a client assert its own
  authority, which C6/§8/§10 forbid). A server without the injected token on a tokened
  session is **downgraded to `watch`** at join, and every write tool is `denied` with no
  state change. Keyless (Decision 7): the operator token is a per-session **capability**
  secret, never a provider API key — the server process carries no API-key variables.

## 9. The context ladder (agent-facing sub-protocol)

The protocol defines a uniform way to request and emit **one application at six
rising altitudes** — the *context ladder*. It is how an agent reasons *down* and
verifies *up*:

| Rung | Altitude | What it answers | Ownership |
|------|----------|-----------------|-----------|
| 1 | **intent** | *why* — the task/goal | producer |
| 2 | **design-system rules** | *what is good* — on-design / accessible / composed | eval-owned, non-normative (§11) |
| 3 | **schema rules** | *what is legal* — `chord/schema.json` + constraints (§3–§4) | normative |
| 4 | **spec** | *what is* — the domain spec (§3) | normative wire |
| 5 | **DOM / layout** | *what rendered* — observation (§6) | normative wire |
| 6 | **screenshot** | *what a human sees* — pixels (§6) | normative wire |

Agents reason **down** the ladder (intent → design rules → schema → spec) and
verify **up** (spec → DOM/layout → screenshot). Rungs 5–6 are the **web
surface-class serialization** of the general observation (§6.1): "what rendered"
and "what a human sees" apply when the consumer has eyes. A headless consumer
(§13) verifies up the ladder via state-transition evidence (§6.3) instead. A
conformant tooling surface **SHOULD** expose each rung as an independently
requestable resource and emit each as an observation; the MCP profile
(§13, §8.5) maps rungs 3–4 to MCP resources. Rung 2 is deliberately *not* normative
(§11): it is eval-owned.

## 10. Conformance

Conformance is defined by **golden vectors**: `(spec → expected observation)`
pairs. A client conforms if, for every golden vector, feeding the spec downstream
(§3) and reading the observation upstream (§6) satisfies the vector's assertions.

Conformance assertions are **semantic, never literal**. Because clients own
presentation (C12), a golden vector MUST NOT constrain DOM literals or pixels;
exact-DOM or pixel-diff vectors are reference-client regression artifacts, not
conformance artifacts. A vector's assertions are drawn from:

- (a) **accept/reject verdicts** identical to the schema's (§3, §5);
- (b) **diagnostic kinds** per §5 (`schema`, `unknown-component`, …);
- (c) **accessibility-tree roles/labels and keyboard operability** per §3.4;
- (d) **capability-intent emission** — the right capability invoked with the
  right target (§7);
- (e) **cross-actor state propagation** — the C8 executed assertions.

The suite therefore distinguishes **invariant assertions** — properties every
variant and every client must satisfy — from **canonical vectors** — exact-output
recordings that apply to the reference client only.

### 10.1 The expected-observation half — frozen field skeleton

A golden vector is a pair: a **spec half** (the input; the seed fixtures already
provide these) and an **expected-observation half** — a `<name>.expected.json`
document recording, in semantic form, what a conformant client MUST observably
produce for that spec. This subsection freezes the *field-level skeleton* of the
expected-observation half so that independent work proceeds against one stable
shape; the recorded field *values* for the seed vectors, and the deterministic
projection that re-derives an observation from a client's upstream report (§6), are
filled in alongside the vectors, and the runner (below) grades against these fields.

The expected-observation half is a JSON object with one member per conformance
assertion class (a)-(e); **no member may carry a DOM-literal or pixel value** (the
never-literal rule, §10 / C12):

| Field | Class | Semantic contents | Never |
|-------|-------|-------------------|-------|
| `verdict` | (a) | `"accept"` or `"reject"`, identical to the schema verdict (§3, §5). | — |
| `diagnosticKinds` | (b) | The **set** of `Diagnostic.kind` values (§5) the vector must surface — order-insensitive, deduplicated; only kind membership is graded, never `message` text or `path`. An empty set means "no diagnostics expected". | messages, paths |
| `accessibility` | (c) | Role/label and keyboard-operability facts per §3.4 (the roles and accessible names of mounted primitives; whether entries are operable). | tag names, `outerHTML` |
| `capabilityIntents` | (d) | The capability tokens invoked with their targets (§7) — raw dotted tokens matched against the spec's declared actions. | handler code, effects |
| `propagation` | (e) | The C8 executed-assertion evidence shape: which authoritative state change a second actor must observe after the first actor's op. | DOM diffs, screenshots |

Frozen semantics that bind every filler and consumer of this format:

- **Per-vector diagnostic-kind set semantics (b).** `diagnosticKinds` is compared as
  a **set**: a vector satisfies class (b) iff the derived observation's diagnostic
  kinds equal the recorded set. A `reject` vector MUST record a non-empty
  `diagnosticKinds`; an `accept` vector records the kinds it still expects (typically
  empty). The `Diagnostic.kind` vocabulary is exactly §5's.
- **Never-literal rule.** No field may contain a DOM markup string, `outerHTML`, a
  CSS selector, or a screenshot/pixel buffer. Exact-DOM and pixel recordings are
  reference-client regression artifacts, explicitly **not** conformance artifacts
  (§10, C12); a structural check enforces this over both halves.
- **Semantic re-derivation.** The expected half is compared against an observation
  **re-derived from a client's upstream report** (§6) by a pure projection over its
  capture/probe/journey/gate outputs — never scraped from markup. Two conformant
  clients with different DOM satisfy the same vector.

This skeleton is the frozen `(spec → expected-observation)` contract; the recorded
seed-vector values and the standalone runner that grades a client against them are
tracked in the bullets below.

- The **seed test vectors** are the example fixtures under
  `examples/*/tests/fixtures/`. Each spec half — `baseline.json`, `nav-surface.json`,
  and the forced-failure `invalid-nav.json` — is now paired with a committed
  `<name>.expected.json` **expected-observation half** in the §10.1 semantic format.
  A deterministic diff test
  (`examples/markdown-editor/tests/conformance-vectors.test.ts`, in the required CI
  `test` job) re-derives each observation from the reference client via
  `vamp/observation.ts` `deriveSemanticObservation` and deep-diffs it against its
  half, so a reference-client regression fails as a fixture diff and an independent
  client has a concrete documented target format. A **standalone conformance runner**
  (`vamp/conformance-runner.ts`) now ships: an independent client — in any
  language — is pointed at it and graded purely through the wire. Invoke it as
  `bun vamp/conformance-runner.ts --vectors <dir> --client <module>`; the runner
  feeds each spec half over the protocol transport (§8.1 /ws join + spec-op, or spec
  injection for a pure renderer), collects the client's upstream observation (§6),
  grades it against the expected-observation half with the SAME `vamp/grading.ts`
  `gradeObservation` the harness uses (§10 (a)-(e), never DOM literals or pixels),
  and exits non-zero with a per-vector report on any failure or when zero vectors
  execute. It imports nothing from `chord-runtime-js/`, `chord-client-js/`, or the
  client under test, so it is the
  executable gate a second-language client (whitepaper §4.7) must clear; the
  reference client passes it in the required CI `test` job
  (`test/conformance-runner.test.ts`).
- The **reference conformance tester** is the harness, **Vamp** (`vamp/`). It is not
  merely a grader: it drives a client through real actions and asserts on real
  observations. Conformance grading is **executed-assertion** grading (C8): "the
  spec loaded" is never evidence; a criterion is proven only by an executed
  cross-actor assertion returning `{ pass, evidence }` from real actions (e.g. an
  `outline` present in one actor's rendered surface after another actor's
  `spec-op`; the outline entries equal the real `Document.headings`; the change
  propagates to a second actor and back).
- Deterministic gates (schema valid, zero unresolved bindings, zero unknown
  components/actions, zero console errors) are the cheapest conformance layer and
  gate before any quality judgement.

## 11. Normative vs eval-owned boundary

A hard boundary — a deliberate design decision of this protocol — separates what
is frozen in the wire from what is graded by evaluation:

- **Normative, machine-checkable core (this document):** the wire format (spec
  schema, §3), the constraint checklist (§4), validation verdicts (§5), the
  observation format (§6), the authority boundary and the capability registry
  (§7), the transport frames (§8), versioning (§12).
- **Non-normative, eval-owned, versioned:** the design-system rules — "good",
  "on-design", "accessible", "well-composed" (rung 2 of the ladder, §9). These
  **MUST NOT** be encoded into `chord/schema.json` or any normative artifact.
  They cannot be frozen into JSON Schema; an eval corpus encodes and grades them
  and is versioned independently.

Consequently: aesthetic and design-quality judgements are *ranking*, never a
*gate* (C8). A conformant client is one that renders legal specs correctly and
reports faithful observations — not one that produces aesthetically pleasing
output. Aesthetic quality is graded by the eval corpus (rung 2, §9), outside
this specification.

## 12. Versioning

- The wire contract is versioned by **`runtimeVersion`**, currently the enum
  `"1"` (C7). A client checks a spec's `runtimeVersion` against its own supported
  set and emits a `version-skew` diagnostic (§5) on mismatch.
- The intended discipline for the wire contract is **semantic versioning**:
  additive, backward-tolerant changes (new optional frame fields such as
  `checkpoint-list`'s `mtime`/`bytes`, §8.2; new studio frames) are minor; a
  breaking change to the spec shape, the component enum (§3.4), or the framework
  frames (§8.1) is a major `runtimeVersion` bump.
- `runtimeVersion` carries **only the major version**. Minor (additive,
  backward-tolerant) changes are unstamped by design: a client detects them only
  by tolerating unknown fields, never by a version check.
- Clients **SHOULD** be backward-tolerant: ignore unknown additive fields rather
  than reject, so that a newer server can serve an older client within the same
  major version.

## 13. Profiles (non-normative)

The harness and the developer shell are **profiles** of this protocol
(non-normative packaging; previously called *bindings* — that word is now
reserved for data binding, §3.3), not peer layers. The same protocol runs in
several profiles, each exposing a subset of the ladder's resources and tools:

| Profile | Channels | Notes |
|---------|----------|-------|
| **runtime / generative-UI** | downstream only, low latency | no eval; a pure rendering client (§2). |
| **test-time** | full ladder + observations + eval gates | the conformance harness (`vamp/`, §10) lives here. |
| **dev-time** | full ladder, human-in-the-loop | the developer shell (watch / steer / DOM-picker) — a human on the same channels. |
| **MCP** *(shipped — stdio, keyless; §8.5)* | ladder rungs as MCP resources + tools | rung 3 (schema) and rung 4 (spec) as read resources at `superfield://ladder/rung3/schema` and `superfield://ladder/rung4/spec`; tools `emit-spec`, `apply-action`, `observe` (the §6.1 abstract observation with §6.3 state-transition evidence). Rungs 5–6 (DOM/screenshot) are the §6.2 web surface-class profile, deferred. Hand-rolled newline-delimited JSON-RPC 2.0 over stdio (no SDK, no new dependency); binds an already-running hub session; every write routes through the authority-gated session path (C6). |
| **headless / agent-consumer** *(reference client shipped — `agent/consumer.ts`)* | spec + `/ws` state, no rendering | a conformant *consumer* that binds the spec directly — entities, actions, roles, state over `/ws` — without rendering; its observations are state-transition evidence (§6.1/§6.3). This is the agent-to-agent path: pixels are for humans; the spec is the interface. Reference `HeadlessConsumer` (join / resolve / role-scoped enumeration / capability invoke / §6.1 `observe`) reuses `chord-runtime-js/store.js` + `chord-runtime-js/validator.js` unchanged; covered by `test/headless-consumer.test.ts`. |

These profiles are **non-normative packaging**. The reference dev-time shell binds
loopback by default (network-exposure control, §8.4), opts into a reachable
address explicitly, and treats the Operator Console as just another fabric client
with no bypass (C13). None of this is required of a conformant client; it is how
the reference implementation binds the protocol for humans and agents.

---

*This document is the source of truth for the Superfield UI protocol. Other
documents (architecture, running instructions, examples) defer to it for the wire
contract, the constraint checklist, and the conformance model.*
