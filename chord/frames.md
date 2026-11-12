# Chord Wire-Frame Contract (NORMATIVE, PINNED)

This document is the **single normative source of truth** for the Chord protocol's
on-the-wire behavior. It exists so that an independent **TypeScript** server and an
independent **Rust** server can each implement Chord and be **byte-compatible**: a
client cannot tell which language served it, and either server can replace the other
mid-session without a client observing a difference.

Every rule below is derived strictly from the reference framework core
(`server/session.ts`, `server/hub.ts`, `server/index.ts`, `server/path-contain.ts`).
Nothing here is invented. Where the reference and the prose disagree, **the reference
behavior wins and is transcribed here verbatim** — this file, not any narrative doc, is
the contract.

> **Conformance keywords.** MUST / MUST NOT / SHALL / SHALL NOT are absolute
> requirements. An implementation that violates any MUST is non-conformant. "Byte-
> compatible" means: given identical ordered input frames on a connection, both servers
> emit the identical set of output frames with identical JSON key/value content (see
> §11 on serialization) to the identical set of connections.

---

## 1. Transport

1.1. **Encoding.** Chord is **JSON text frames over WebSocket**. Every WebSocket
message is exactly **one JSON value, which MUST be a JSON object** (`{...}`). There is
no framing, length prefix, batching, or newline-delimited multiplexing. One WebSocket
message ⇔ one protocol frame.

1.2. **Endpoint.** The server accepts WebSocket upgrades **only at path `/ws`**. An
upgrade request to any other path MUST be destroyed (connection closed) without a
WebSocket handshake. The WebSocket shares the HTTP listener port (no separate socket).

1.3. **Decode discipline.** Each inbound message is parsed as JSON **data only**. It is
NEVER `eval`'d, executed, or otherwise interpreted as code (C5). If `JSON.parse` fails,
the server MUST reply on the same connection with:

```json
{ "t": "error", "reason": "bad-json" }
```

and MUST NOT close the connection for a parse failure. Subsequent frames on the same
connection are still processed.

1.4. **Send discipline.** The server sends a frame only when the underlying socket is
open. A send to a closed/closing socket is silently dropped (the connection is reaped on
its own close event). A dead connection MUST NOT abort a broadcast to other connections
(§7.3).

1.5. **Connection identity is blank until join.** A freshly connected client carries
`actor = null`, `role = ""` (empty string), `sessionId = null`, `session = null`.
Identity is stamped **server-side, only by the `join` frame** (§4, §8). It is NEVER
read from any later frame.

1.6. **Frame type field.** Every frame — inbound and outbound — carries a string field
`t` naming the frame type. A message that is not an object, or whose `t` is not a
string, is rejected with `bad-message` (§5.1).

---

## 2. Roles in scope for this contract

This contract covers the **framework core only**. The core recognizes the following
concepts:

- An **actor** — an opaque string id named by the client at join, and matched against
  the join ticket (§4.1.1).
- A **role** — an opaque string bound by the server at join. It comes from the
  app-signed join ticket (§4.1.1), never from the join frame alone. The core assigns
  no meaning to specific role strings except:
  - `"watch"` is **observe-only**: excluded from presence (§9) and, like any
    unprivileged role, denied every authority-gated op (§6).
- **Capabilities** — see the `OP_CAPABILITY` map (§6.1).
- The **authority policy** — a frozen `{ roles, actions }` structure pinned at session
  creation (§10). It is the sole authorization boundary.

Whether a given role string may perform a gated op is decided **entirely** by the
authority policy via the `isAllowed` algorithm (§6.2), never by the role string itself.

---

## 3. Frame catalog overview

**Inbound (client → server), framework frames — normative core:**

| `t`        | Purpose                          | Section |
|------------|----------------------------------|---------|
| `join`     | Bind identity, enter a session   | §4.1    |
| `doc-op`   | Edit a document (LWW title/body) | §4.2    |
| `spec-op`  | Replace the active spec          | §4.3    |
| `nav`      | Move the shared cursor           | §4.4    |

**Outbound (server → client), framework frames — normative core:**

| `t`      | Purpose                                | Section |
|----------|----------------------------------------|---------|
| `state`  | Full authoritative session snapshot    | §8      |
| `denied` | An authority-gated op was refused      | §5.2    |
| `error`  | A malformed / invalid / unknown frame  | §5.1    |

**Studio frames — OUT OF THE NORMATIVE CORE.** All studio/tooling frames (telemetry,
pre-join read queries, token-gated intents, etc.) are **additive tooling** and are NOT
part of this contract. See §12. A conformant Chord server MUST implement the framework
frames above and MUST NOT require any studio frame for byte-compatibility.

---

## 4. Inbound framework frames (client → server)

Field types are strict. A field described as "string" MUST be a JSON string; a value of
the wrong type is handled exactly as specified below (usually: treated as absent, or
rejected). Servers MUST NOT coerce types beyond what is stated.

### 4.1. `join`

```json
{ "t": "join", "session": "<string>", "actor": "<string>", "ticket": "<string?>",
  "role": "<string?>", "seed": "<string?>", "token": "<string?>" }
```

- `session` (string, **required**) — the session id to enter.
- `actor` (string, **required**) — the actor id to bind to this connection.
- `ticket` (string) — the app-signed join ticket (§4.1.1). It names the role to bind.
- `role` (string, optional) — a role the client asks for. A server that verifies
  tickets ignores it.
- `seed` (string, optional) — a version-of-record fixture **base name** that seeds a
  newly-created session's active spec (§10.4). If absent or not a string, treated as
  unset (baseline).
- `token` (string, optional) — an authentication token consumed ONLY by the studio
  extension's downgrade seam (§6.5, §12). The core itself does not interpret it.

**Validation.** If `session` is not a string **or** `actor` is not a string, the server
MUST reply `{ "t": "error", "reason": "bad-join" }` and MUST NOT bind identity or create
a session.

**Ticket.** The server MUST then verify `ticket` (§4.1.1). If `ticket` is absent, not a
string, not valid under the server's key, expired, or names another session or actor,
the server MUST reply `{ "t": "error", "reason": "bad-join" }` and MUST NOT bind identity
or create a session. A server with no ticket key refuses every join this way.

**Effect (in order).** On a valid join the server MUST:
1. Bind `client.sessionId = session`, `client.actor = actor`.
2. Take `role` from the verified ticket. The frame's `role` field is never bound.
3. Resolve `seed` (string, else unset); get-or-create the session (§10.4).
4. Apply the `beforeJoin` downgrade seam **if an extension is present** (§6.5). The seam
   MAY only downgrade `role`; the resolved role is then bound.
5. Bind `client.role = role`, `client.session = session`.
6. Add the client to the session and **broadcast a fresh `state` frame to every client
   in the session** (§7, §8) — this delivers presence and full state to the joiner and
   updates presence for existing members.

> **Role is asserted exactly once.** The join ticket is the **only** place a client's
> role is accepted. It is bound to the connection and MUST NEVER be re-read from any
> later `doc-op` / `spec-op` / `nav` frame (C5). A later op that carries a `role` field
> MUST have that field ignored entirely.

### 4.1.1. Where the role comes from: the join ticket

The browser writes the join frame, so the role cannot come from it. The app that holds
the user's session (for the Melt reference web app, `GET /api/chord`) mints a **join
ticket** and hands it to the client, which passes it on unchanged. The Chord server
verifies it with a key it shares with that app and binds the role the ticket carries.

- **Form.** `<payload hex>.<mac hex>`, lowercase hex. The payload is the UTF-8 JSON
  object `{ "session": "<string>", "actor": "<string>", "role": "<string>", "exp": <unix seconds> }`.
  The mac is HMAC-SHA256 of the payload bytes under the shared key (at least 32 bytes).
- **Valid** when the mac verifies in constant time, the payload has all four fields with
  those types, `exp` is later than the server's clock, and `session` and `actor` equal
  the join frame's.
- **Keys.** `chord-server-rs` reads its key from `CHORD_JOIN_TICKET_KEY_FILE`. The
  reference web app reads the same key from `WEB_REFERENCE_CHORD_TICKET_KEY_FILE`.

`chord-server-rs` implements this section. The TypeScript studio server
(`studio/server`) predates it: it binds the requested role and applies its token seam
(§6.5).

### 4.2. `doc-op`

```json
{ "t": "doc-op", "session": "<string>", "docId": "<string>",
  "patch": { "title": "<string|null?>", "body": "<string|null?>" } }
```

- Requires a prior `join` on this connection (else `not-joined`, §5.1).
- **Authority-gated** against capability `entity.save` (§6).
- `docId` selects the target document by identity (`documents.find(d => d.id === docId)`).
- `patch` MUST be a non-null object (else `bad-patch`, §5.1).

**Apply semantics — Last-Writer-Wins (C11):**
- For each `[key, value]` in `patch`, the server applies `doc[key] = value` **iff**
  BOTH hold:
  1. `key` is one of the **editable document fields**: exactly `"title"` or `"body"`.
     (`headings` is derived; `id` is identity — **neither is writable via a patch**.)
  2. `value` is a **string OR `null`** (`typeof value === "string" || value == null`).
- Any patch key not in `{title, body}`, and any value that is neither string nor null,
  is **silently ignored** (skipped) — not an error.
- There is **no merge, no conflict detection, no version vector**. The most recent
  qualifying write wins. This is intentional (C11: offline read only; no write queue).

If the op qualifies (doc found, patch valid), the server applies the surviving fields
and broadcasts a fresh `state` (§7). If the doc is unknown or the patch is bad, an
`error` frame is sent to the originating connection only and **no broadcast** occurs.

### 4.3. `spec-op`

```json
{ "t": "spec-op", "session": "<string>", "spec": { ... } }
```

- Requires a prior `join` (else `not-joined`).
- **Authority-gated** against capability `entity.save` (§6).
- `spec` MUST be a non-null, **non-array** object (`typeof spec === "object" && spec &&
  !Array.isArray(spec)`), else `{ "t": "error", "reason": "bad-spec" }` and no broadcast.

**Apply semantics — unvalidated replace:**
- The server replaces the session's active spec wholesale: `this.spec = clone(spec)`.
- **No schema validation, no repair, no fallback** is performed server-side. Validation/
  repair is deliberately the client runtime's job (C9). The server MUST accept a
  structurally-object spec even if semantically invalid.
- **Authority is NOT touched.** Any `roles` / `actions` the incoming spec carries are
  **presentation only**. The frozen authority policy (§10) is never re-derived from a
  spec-op. A spec-op can reshape surfaces but can NEVER widen who may mutate (C6).

On success, broadcast a fresh `state` (§7).

### 4.4. `nav`

```json
{ "t": "nav", "session": "<string>", "docId": "<string?>", "headingId": "<string?>" }
```

- Requires a prior `join` (else `not-joined`).
- **NOT authority-gated** (§6.4). Any joined actor — including one whose role holds no
  mutating capability — MAY move the shared cursor. `nav` changes what is *shown*, never
  what is *permitted*.

**Apply semantics:**
- `docId`: if a string, use it; **otherwise default to the current `nav.docId`** (the
  cursor stays on the current document).
- `headingId`: if a string, use it; **otherwise `null`**.
- Sets `nav = { docId, headingId }`.

`nav` always succeeds (given a prior join) and broadcasts a fresh `state` (§7).

---

## 5. Outbound diagnostic frames & the exact reason-string table

### 5.1. `error`

```json
{ "t": "error", "reason": "<string>" }
```

Sent to the **originating connection only**; never broadcast; never mutates state.

### 5.2. `denied`

```json
{ "t": "denied", "op": "<op-type>", "reason": "<string>" }
```

Sent to the **originating connection only** when an authority-gated op fails the
authority check (§6). Carries the `op` type that was denied. Never broadcast; never
mutates state.

### 5.3. Exact reason strings — NORMATIVE TABLE

These strings are part of the wire contract and MUST match **byte-for-byte** (including
punctuation, quoting, and interpolation) across implementations. `<...>` marks
interpolated runtime values.

| Frame    | `reason` (exact)                                          | Emitted when                                                                 | Origin        |
|----------|-----------------------------------------------------------|------------------------------------------------------------------------------|---------------|
| `error`  | `bad-json`                                                | Inbound message is not parseable JSON (§1.3)                                  | transport     |
| `error`  | `bad-message`                                             | Parsed value is not an object, or `t` is not a string (§1.6)                 | hub route     |
| `error`  | `bad-join`                                                | `join` frame's `session` or `actor` is not a string (§4.1)                    | hub route     |
| `error`  | `not-joined`                                              | `doc-op`/`spec-op`/`nav` arrives with no prior join on the connection (§4)    | hub route     |
| `error`  | `unknown-op:<t>`                                           | Frame `t` is not a known framework op and no extension claims it (§5.4)       | hub / session |
| `error`  | `unknown-doc:<docId>`                                      | `doc-op` targets a `docId` with no matching document (§4.2)                   | session       |
| `error`  | `bad-patch`                                               | `doc-op` `patch` is missing or not an object (§4.2)                           | session       |
| `error`  | `bad-spec`                                                | `spec-op` `spec` is missing, non-object, or an array (§4.3)                   | session       |
| `denied` | `role '<role>' lacks capability '<cap>'`                  | An authority-gated op fails `isAllowed` (§6). `<role>` = bound role, `<cap>` = required capability | session |

**Interpolation format is exact.** For `denied`, the reason MUST be produced as the
literal template:

```
role '<role>' lacks capability '<cap>'
```

with single quotes around both the bound role string and the required capability string.
Example: an empty-role client attempting `doc-op` yields exactly
`role '' lacks capability 'entity.save'`.

For `unknown-op`, the reason is the literal `unknown-op:` immediately followed by the
raw frame's `t` value (`unknown-op:<t>`, no space). For `unknown-doc`, `unknown-doc:`
immediately followed by the raw `docId` value. The reference implementation interpolates
the raw value directly (`unknown-doc:${msg && msg.docId}`, server/session.ts), so when
`docId` is absent/undefined the JavaScript template rendering of the missing value
produces the literal string `undefined` — the reference emits `unknown-doc:undefined`;
see §11.5.

### 5.4. `unknown-op` origin distinction (both byte-identical)

`unknown-op:<t>` is emitted in **two** structurally-distinct situations that produce the
**same wire bytes**:
- **Hub route:** a frame whose `t` is none of `join`/`doc-op`/`spec-op`/`nav` and which
  no extension `handle` hook claims → `unknown-op:<t>` (§8-route step, hub).
- **Session handle:** never reached for the four known ops, but if an op is routed to
  `Session.handle` with a `t` absent from `OP_CAPABILITY`, it emits `unknown-op:<t>` and
  denies. (In the pure core the four framework ops all have capabilities, so this path
  is defensive.)

A conformant server MUST emit `unknown-op:<t>` for any unrecognized frame type after the
extension seam (if any) declines it.

---

## 6. Authority: the capability gate

### 6.1. `OP_CAPABILITY` map (frozen, normative)

Each mutating op requires exactly one capability:

| Op        | Required capability |
|-----------|---------------------|
| `doc-op`  | `entity.save`       |
| `spec-op` | `entity.save`       |
| `nav`     | `view.navigate`     |

This map is **frozen** (immutable) and is the only source of the op→capability mapping.
An op type not present in this map has no capability and, if dispatched to the session
handler, yields `unknown-op:<t>` (§5.4).

### 6.2. `isAllowed(policy, role, requiredCapability)` — the authorization algorithm

Pure, deterministic, server-side. Returns `true` **iff** the policy declares an action
that both carries the required capability AND is granted to the role. Precise algorithm:

```
isAllowed(policy, role, requiredCapability):
  if policy is null/undefined            -> false
  if role is not a string                -> false
  granted = policy.roles?.[role]
  if granted is not an array             -> false
  actions = policy.actions is array ? policy.actions : []
  for action in actions:
    if action is truthy
       and action.capability === requiredCapability
       and granted.includes(action.name):
      return true
  return false
```

All guard failures return `false` (deny-by-default). The `policy` argument passed by the
core is ALWAYS the session's **frozen authority** (§10), never the mutable active spec.

### 6.3. The gate in `Session.handle`

For an inbound op:
1. Look up `cap = OP_CAPABILITY[op]`. If none, emit `unknown-op:<op>`, deny (return
   false, no broadcast).
2. **If `op !== "nav"`** and `isAllowed(authority, client.role, cap)` is false → emit
   `denied` with the exact reason string (§5.3), return false, **no broadcast**.
3. Otherwise dispatch to the per-op apply routine (§4.2–§4.4). If the apply routine
   returns false (e.g. `unknown-doc`, `bad-patch`, `bad-spec`), short-circuit: **no
   broadcast**.
4. On successful apply, broadcast a fresh `state` (§7) and return true.

The role checked is **`client.role`** — the connection-bound role from join — never a
role field on the op frame (C5).

### 6.4. `nav` is explicitly NOT authority-gated

`nav` bypasses step 2 above. Any joined actor (including `watch`, including empty-role)
MAY move the shared cursor. This is a deliberate exception: navigation changes what is
*shown*, not what is *permitted*. Implementations MUST NOT gate `nav`.

### 6.5. Watch-downgrade-never-reject (studio seam boundary)

The core exposes a single `beforeJoin` seam that an optional extension may use. The seam
MAY **only downgrade** the requested role (return a role that is a downgrade, e.g.
`watch`); it MUST NOT widen the role, apply an op, or broadcast. The reference studio
policy is: **a tokenless privileged role claim on a token-gated session is downgraded to
`watch`, never rejected** — the join still succeeds, at reduced authority.

For a **pure framework Chord server with no extension**, `beforeJoin` is inert: the
ticket's role is bound as-is (subject to the authority gate at op time). Token
interpretation and the downgrade policy itself are **studio tooling, out of the
normative core** (§12). What IS normative here: the seam may only ever downgrade, and a
gated join is never converted into a rejection by the core. The seam runs after the
ticket check (§4.1.1): a join with no valid ticket is refused before it.

---

## 7. Broadcast semantics

7.1. **Full-state rebroadcast.** Every successful state mutation (a qualifying
`doc-op`/`spec-op`/`nav`) and every membership change (`join`, `leave`) causes the
server to build **one** fresh `state` snapshot (§8) and send it to **every** client
currently in the session. There are no deltas or per-client diffs — the full snapshot is
the only state-transfer mechanism. This is what makes actor A's op appear for actor B.

7.2. **Single snapshot, fanned out.** The server builds the snapshot **once** and sends
the identical frame object to each connection. All recipients in a session observe
identical `state` content for a given mutation.

7.3. **Dead-connection isolation.** Sending to a closed/failed connection MUST NOT abort
the fan-out. Per-connection send errors are swallowed; the dead connection is reaped on
its own close event.

7.4. **No broadcast on denial/error.** A denied or errored op (§5, §6) sends its
diagnostic frame to the originating connection only and MUST NOT broadcast state.

---

## 8. The `state` frame (server → client)

The full authoritative snapshot. Emitted on join, leave, and every successful mutation.

```json
{
  "t": "state",
  "session": "<session id>",
  "spec": { ... },
  "documents": [ ... ],
  "nav": { "docId": "<string|null>", "headingId": "<string|null>" },
  "presence": [ "<actor>", ... ],
  "variants": [ ... ],
  "grades": [ ... ],
  "summary": <any|null>,
  "tasks": [ ... ]
}
```

**Keys — all NINE are normative and MUST be present in every `state` frame:**

| Key         | Type            | Meaning                                                             |
|-------------|-----------------|---------------------------------------------------------------------|
| `t`         | `"state"`       | Frame type (constant).                                               |
| `session`   | string          | The session id.                                                     |
| `spec`      | object          | The active domain spec (baseline, or as last replaced by spec-op).  |
| `documents` | array           | The editable documents (each has at least `id`; `title`/`body`).    |
| `nav`       | object          | Shared cursor `{ docId, headingId }` (each string-or-null).         |
| `presence`  | array of string | Actor ids present, first-seen order, excluding `watch` (§9).        |
| `variants`  | array           | Additive session collection (empty unless seeded).                  |
| `grades`    | array           | Additive session collection (empty unless seeded).                  |
| `summary`   | any or `null`   | Additive session value (default `null`).                            |
| `tasks`     | array           | Additive session collection (empty unless seeded).                  |

**Notes:**
- The four additive collections (`variants`, `grades`, `summary`, `tasks`) are shared
  session STATE bound by path from a spec, NOT new frame types and NOT vocabulary. They
  MUST always be present. For a project that seeds none, they are empty (`[]`) /
  `summary` is `null`. Byte-compatibility requires both servers to always emit these
  keys with those defaults.
- The `summary` default is `null` (nullish-coalescing default). Empty-array collections
  default to `[]`.
- Any narrative doc example that omits the additive keys is illustrative/stale; the wire
  frame ALWAYS carries all nine keys.

---

## 9. Presence

`presence` is the ordered list of **unique actor ids currently in the session**, subject
to:
- Iterate connections in **first-seen insertion order** (the order they joined / were
  added to the session's client set).
- **Skip** any connection whose bound `role === "watch"` (C14: watch is observe-only,
  never a participant).
- **Skip** any connection whose `actor` is `null`/absent.
- **Deduplicate**: an actor id already emitted is not repeated (the first connection for
  that actor fixes its position).

The result is a JSON array of strings. The ordering MUST be deterministic and identical
across implementations given the same join order.

---

## 10. Authority derivation & session seeding (load-bearing)

10.1. **Two independent spec surfaces.** A session distinguishes:
- **`authority`** — the frozen authorization policy. The sole boundary for gated ops.
- **`spec`** — the mutable active domain surface (what the UI renders). Replaceable by
  spec-op. Presentation only for authorization purposes.

10.2. **Authority is frozen from the BASELINE at construction.**
```
authority = FREEZE({
  roles:   clone(baseSpec.roles   || {}),
  actions: clone(baseSpec.actions || []),
})
```
`authority` is derived ONLY from the **baseline** spec, is **immutable** for the life of
the session, and is **NEVER re-derived** from the active spec. A `seedSpec` (§10.4)
seeds `this.spec` ONLY — it never influences `authority`. Therefore a hostile seed or
spec-op can reshape surfaces but can NEVER widen authorization (C6). This is the central
security invariant of Chord and MUST be preserved exactly.

10.3. **Active spec source.** `this.spec = clone(seedSpec || baseSpec)`. With no seed,
the active spec is a clone of the baseline (default path).

10.4. **Session creation & seed pinning.** The **first** joiner of a session id pins its
seed:
- If the join's `seed` is a string, present, and not `"baseline"`, the server resolves
  it as a fixture base name via the containment guard (§10.5). On success, that fixture
  becomes `seedSpec` and `seedName = seed`. On miss or containment escape, the server
  MUST emit a **LOUD** warning (log to stderr; reference text: `[session] seed '<ref>'
  not found or escaped containment for session '<id>'; falling back to baseline.`) and
  fall through to the baseline. A hostile/bad seed NEVER silently wins.
- Subsequent joiners of an existing session reuse it and **ignore** their `seed`.

Note: seed resolution affects only the active `spec`; `authority` is the baseline
regardless (§10.2).

10.5. **Containment guard (seed & static paths).** A client-supplied fixture name is
resolved through the shared path-containment guard before any file read. The guard
refuses, resolving to a baseline fallback (seed) or a 404/refusal (static), on **either**
of two independent escapes:
1. **Logical traversal** — a `..` traversal or absolute path that resolves outside the
   base dir.
2. **Symlink escape** — a path (or its deepest existing in-sandbox ancestor) whose real
   path escapes the base dir.

Reader mode strips a malformed request to a within-root miss; strict (write) mode
refuses a hostile name outright. `null` from the guard is the LOUD baseline-fallback
signal. An independent Rust/TS server MUST implement both escape defenses to be
containment-compatible.

---

## 11. Serialization & byte-compatibility rules

For two implementations to be byte-compatible, they must agree not just on frame shapes
but on serialization details:

11.1. **UTF-8 JSON text.** Frames are UTF-8 JSON. Object key insertion order in a frame
follows the field order documented here (`t` first, then as listed). Consumers MUST NOT
depend on key order, but producers SHOULD emit the documented order for diff stability.

11.2. **No extra framework keys.** A framework frame MUST contain exactly the keys
documented for it (plus none). Servers MUST NOT add undocumented keys to framework
frames. (Studio frames are separate — §12.)

11.3. **`null` vs absent.** Where a field defaults to `null` (`nav.docId`,
`nav.headingId`, `summary`), the key MUST be present with an explicit `null`, not
omitted.

11.4. **Numbers & timestamps.** `createdAt` and `seedName` are **session-internal**
bookkeeping, NOT part of any wire frame — they MUST NOT appear on the wire in the core
framework frames. (They exist for a studio registry, which is out of core, §12.)

11.5. **Interpolation of missing values in reason strings.** Reason strings interpolate
raw values (§5.3). The reference implementation interpolates the raw value directly into a
JavaScript template literal (`unknown-doc:${msg && msg.docId}`, server/session.ts), so an
absent/undefined field renders as the literal string `undefined`, not as an empty tail:
a missing `docId` yields `unknown-doc:undefined`. To stay byte-compatible with the
reference, a conformant reimplementation MUST reproduce this exact rendering (the literal
token `undefined`) rather than substituting an empty string or its own language's token.

11.6. **The `denied` reason echoes the bound role literally.** The `<role>` in the
`denied` reason is the exact bound role string, including the empty string (`role ''
...`). No normalization, casing, or substitution.

---

## 12. Studio frames are OUT of the normative core (additive tooling)

The following are **explicitly NOT part of this contract**. A conformant Chord server
MUST NOT require any of them and MUST route any such frame through the optional extension
seam (which, if absent, yields `unknown-op:<t>`):

- **Outbound telemetry (watch-only, never mutate/broadcast core state):** `frame`
  (screencast), `agent-stream`, `agent-log`, `chat-mirror`.
- **Pre-join read queries:** `list-sessions` → `session-list`; `list-checkpoints` →
  `checkpoint-list`.
- **Token-gated intents:** `chat`, `annotate`, `steer`, `commit`, `fork`; the direct
  reply `session-forked`.
- **Token gating & role downgrade policy** (the meaning of the `join` `token` field, and
  the watch-downgrade decision) — these live in the studio extension's `beforeJoin`, NOT
  the core.

These frames are additive tooling composed onto the hub via a single extension seam. They
never mutate or broadcast the authoritative `state`. A byte-compatible pair of core Chord
servers is defined **without** any of them. An implementation MAY offer them, but they are
outside this normative contract and outside the byte-compatibility guarantee.

---

## 13. Conformance checklist (MUST)

An implementation is a conformant Chord core server iff all hold:

1. Accepts WebSocket upgrades only at `/ws`; one JSON object per message; `bad-json` on
   parse failure without closing (§1).
2. Blank identity until join; role/actor/session stamped only by `join`, never re-read
   from later ops (§1.5, §4.1). The role is the verified join ticket's; a join with no
   valid ticket is refused with `bad-join` (§4.1.1).
3. Implements the four inbound framework frames with the exact validation and apply
   semantics of §4.
4. `doc-op` is LWW on `title`/`body` only, string-or-null only, silently skipping other
   keys/values (§4.2).
5. `spec-op` replaces the active spec unvalidated and never touches authority (§4.3,
   §10.2).
6. `nav` is NOT authority-gated; defaults `docId` to current, `headingId` to null
   (§4.4, §6.4).
7. Authority is `isAllowed(frozen-baseline-authority, bound-role, cap)` with the exact
   deny-by-default algorithm; gated ops that fail emit the exact `denied` string (§6,
   §5.3).
8. `OP_CAPABILITY` = `{doc-op: entity.save, spec-op: entity.save, nav: view.navigate}`
   (§6.1).
9. Every mutation and membership change broadcasts one full `state` snapshot to all
   session members; denials/errors do not broadcast (§7, §8).
10. `state` carries all nine keys with the documented defaults (§8).
11. `presence` = unique actors, first-seen order, excluding `watch` and null actors
    (§9).
12. Authority frozen from baseline at construction, never re-derived; seed influences
    only the active spec; hostile seed loses loudly to baseline (§10).
13. Both containment escapes (logical traversal + symlink) are refused (§10.5).
14. Emits every reason string in §5.3 byte-for-byte, reproducing the reference's raw
    interpolation of missing values — including the literal `undefined` token in
    `unknown-doc:undefined` (§5.3, §11.5).
15. Requires no studio frame; routes unknown frames to the extension seam, else
    `unknown-op:<t>` (§12, §5.4).

---

## Summary

- Chord is one JSON object per WebSocket message on `/ws`; identity is stamped
  server-side only at `join` and never re-read from later ops. The role comes from an
  app-signed join ticket, never from the join frame alone.
- Four inbound framework frames: `join`, `doc-op` (LWW title/body, string-or-null),
  `spec-op` (unvalidated replace, never touches authority), `nav` (NOT authority-gated,
  defaults docId to current / headingId to null).
- Three outbound framework frames: `state` (nine mandatory keys, full-snapshot
  rebroadcast to all on every mutation/membership change), `denied`, `error`.
- Authority is `isAllowed(frozen-baseline-policy, bound-role, capability)`, deny-by-
  default; `OP_CAPABILITY` maps doc-op/spec-op→`entity.save`, nav→`view.navigate`.
- Reason strings are byte-exact (`bad-json`, `bad-message`, `bad-join`, `not-joined`,
  `unknown-op:<t>`, `unknown-doc:<id>`, `bad-patch`, `bad-spec`, and denied =
  `role '<role>' lacks capability '<cap>'`).
- Authority is frozen from the baseline at construction and never widened by a spec-op or
  seed; presence excludes `watch` in first-seen order; both path-containment escapes are
  refused; all studio frames are additive tooling explicitly outside the normative core.
