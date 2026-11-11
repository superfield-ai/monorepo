# Product suite: Chord, Studio, Blueprint, Wham, Sharp, Nexum

Reviewed at `d7a479d2` on 11 November 2026. Read-only review. No build, test, or container was run. Every finding below comes from reading the cited lines.

## Verdict

1. Goals: only the Chord contract pin, the Rust Chord server, the Alpine client, and the Blueprint rule tooling are proven by a test that CI runs. Nexum, most of Sharp, Wham, the TypeScript Studio, and `evals/` have no consumer on the path to a customer.
2. Protocol: the core is small (seven frame types). The cost sits around it: four copies of the contract, three validators, two servers, two Vamp implementations, and a 756-line vector format that pins five vectors.
3. Security: the Studio token gate has two confirmed bypasses (the vouched actor name is public, and publishing rewrites the authority baseline). Neither WebSocket server checks Origin or bounds a frame.
4. Blueprint keeps rule text away from unapproved upstreams. Nothing keeps it away from the caller.
5. The fail-open rule loader named in `docs/architecture.md` is gone with the appliance. A smaller form of it lives in the Blueprint engine and evaluator (the empty rule set finding, SUITE-8).

## Strategic goals grading

Grades: **proven** (an executing test in CI covers it), **unproven** (code exists, CI does not run it or runs it against a stand-in), **stub**, **absent**, **orphaned** (no consumer on the path to a customer).

| Product or goal                                                                              | Grade                                                     | Evidence                                                                                                                                                                                                                                                                                    |
| -------------------------------------------------------------------------------------------- | --------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Chord contract pin (`runtimeVersion` 1)                                                      | proven                                                    | `chord/runtime-v1.pin.json` hashes 13 artifacts. `studio/chord-server-rs/tests/contract_pin.rs` and `melt/crates/melt-ui/tests/contract_pin.rs` check it.                                                                                                                                   |
| Chord frame rules (the 15 MUST items of `chord/frames.md` section 13)                        | proven for the Rust server only                           | `studio/chord-server-rs/tests/ws_conformance.rs` is Rust-only. The pinned vectors cover verdicts (four) and membership (one), not the 15 items.                                                                                                                                             |
| `chord-server-rs`                                                                            | proven, test-only consumer                                | Platform and web-reference link it as a dev-dependency (`platform/Cargo.toml:98`, `melt/examples/web-reference/Cargo.toml:31`). Platform's runtime uses `melt-ui`'s own embedded contract (`platform/src/api_catalog.rs:14`).                                                               |
| `studio/server`, `studio/studio`, `studio/agent`, `studio/vamp` (TypeScript)                 | unproven and orphaned                                     | `scripts/ci-gates.sh:40-41` leaves studio out of `ci` apart from `chord-server-rs`. No Platform code imports them. About 9,300 source lines plus 7,700 test lines.                                                                                                                          |
| `studio/chord-client-js`, `studio/chord-runtime-js`                                          | proven through web-reference                              | `melt/examples/web-reference/web/src/components/chordScreen.ts:57-60` imports both. `platform/tests/stage5_surface.rs` draws through them in a browser.                                                                                                                                     |
| `melt/examples/web-reference` (demo delivery path)                                           | proven for honest clients                                 | `melt/examples/web-reference/tests/web_reference.rs`. The role is self-declared on the socket (the role finding, SUITE-4).                                                                                                                                                                  |
| Milestone M8 exit gate ("unprivileged actions fail")                                         | proven in `melt-ui` service path, not on the Chord socket | `platform/tests/stage5_surface.rs:512-533` calls `execute_action("viewer", ...)` server-side.                                                                                                                                                                                               |
| Blueprint rules, validator, graph                                                            | proven                                                    | `blueprint/ci/gates.sh` runs in every gate mode (`scripts/ci-gates.sh:466-480`).                                                                                                                                                                                                            |
| Blueprint deterministic audit (milestone M4)                                                 | stub                                                      | `blueprint/evaluate_rules.ts:57-59` holds one check, `retired-terms`, with `covers: []`. Every catalog rule is reported "not evaluated".                                                                                                                                                    |
| Blueprint engine (grounded answers)                                                          | unproven                                                  | Tested against a scripted upstream only. `blueprint/engine/engine.json` ships `approved_upstreams: []`.                                                                                                                                                                                     |
| Expert model (milestone M9)                                                                  | absent                                                    | Disclosed in `blueprint/docs/plan.md`.                                                                                                                                                                                                                                                      |
| Wham                                                                                         | orphaned (research, wontfix)                              | Only `melt/examples/wham-demo` links it. About 38,800 lines under `wham/crates`, 851 in the demo.                                                                                                                                                                                           |
| Sharp                                                                                        | one verb consumed, rest orphaned                          | `ci/select-packages.sh:83-101` runs `sharp symbol-selection`. That uses `symbol_graph.rs` (1,733 lines), `rust_analyzer_client.rs` (642), and parts of `gitlib.rs`. The other 14,900 or so source lines (land, merge, mono, task, episode, hooks) have no caller outside Sharp's own tests. |
| Nexum                                                                                        | orphaned                                                  | No crate names `nexum` as a dependency. No `use nexum` exists outside `crates/nexum`. 4,895 source lines, 1,766 test lines. Its seed still creates `forge.runtime_signals` for the removed appliance.                                                                                       |
| `evals/`                                                                                     | orphaned                                                  | 503 lines of Markdown specs. The runner crate is deleted (`evals/README.md:3`). `scripts/ci-gates.sh:313` still runs the self-test of a gate for an eval that never runs (220 script lines).                                                                                                |
| PRD: company brain, fail-closed Blueprint gate, Studio control panel, outcome-level approval | absent in this area                                       | The appliance crates that held them were removed on 2 November 2026. The strategy says Melt and Platform deliver them (`docs/engineering-strategy.md:186`). No code in this area does.                                                                                                      |

The tension is real. `docs/prd.md` describes an on-prem appliance. The only code left that was written for that appliance is Nexum, Sharp, `evals/`, and the TypeScript Studio. None of them is on Platform's path except one Sharp verb used by CI.

## Protocol simplicity

**Counts.**

- Framework frames: 7 (four inbound: `join`, `doc-op`, `spec-op`, `nav`. Three outbound: `state`, `denied`, `error`).
- Studio frames: 14 (`frame`, `agent-stream`, `agent-log`, `chat-mirror`, `list-sessions`, `session-list`, `list-checkpoints`, `checkpoint-list`, `chat`, `annotate`, `steer`, `commit`, `fork`, `session-forked`).
- Capabilities: 5. Three are enforced (`entity.save`, `studio.steer`, `studio.publish`). `view.navigate` is mapped to `nav` yet never checked (`studio/server/session.ts:340`, `studio/chord-server-rs/src/session.rs:332`). `surface.promote` has no wire operation (SUITE-13).
- Schema: 215 lines, 19 components, 7 field types, 5 view types. One runtime version, one registry version.
- Contract prose: `chord/frames.md` is 616 lines. `chord/conformance/VECTOR-FORMAT.md` is 756 lines. It defines five assertion classes. Only two have pinned vectors.

**Which server is the reference?** `chord/frames.md:9-13` says the TypeScript core is the reference and wins any disagreement. CI runs only the Rust server. Platform's runtime uses neither. The byte-compatibility claim (`chord/frames.md:15-19`) is not tested by any shared frame vector, and it is false in three places (SUITE-12). Pick the Rust server as the reference. It is the one CI proves.

**What the vectors do not cover.** The 15-item checklist in `chord/frames.md` section 13 has no pinned vector. The membership vector pins a rule that `chord/frames.md` never states (section 4.1 is silent on a second join). The verdict vectors pin a validator that the frames contract calls the client's job (section 4.3).

**What can be deleted or merged with no lost guarantee.**

1. Three of four contract copies. `chord/`, `studio/chord/`, `studio/chord-runtime-js/` and `melt/crates/melt-ui/contract/` hold byte-identical `schema.json` and `capabilities.json` (same SHA-256). I found no code that reads the root `chord/` copy. Keep one. Generate or symlink the rest.
2. The `session` field on `doc-op`, `spec-op` and `nav`. Both servers ignore it and use the bound session.
3. Four of the nine `state` keys (`variants`, `grades`, `summary`, `tasks`). They are operator-console data inside the framework frame (`chord/frames.md:424-428`). Move them to a studio frame.
4. `view.navigate` in the op map, or the exemption for `nav`. Today the map names a capability that the gate skips by rule.
5. `surface.promote`. No server implements it.
6. Three of the six Rust Vamp checks from the publication gate. `console-clean`, `journey-cross-actor` and `journey-unprivileged-denied` run against a fresh server built from the baseline (`studio/chord-server-rs/src/vamp.rs:385-392`). The candidate spec cannot change their result, because `spec-op` accepts any object and authority is frozen from the baseline. They are server tests. `ws_conformance.rs` already holds them.
7. One of the two Vamp implementations. The TypeScript one (3,090 lines: four gates, journeys, heuristics, a ranking judge) is not in CI. The judge ranks only and never gates (`studio/vamp/judge.ts:4`). The first customer needs the gate, not the ranking.
8. One of the two hand-written pin verifiers (`studio/chord-server-rs/src/pin.rs`, `melt/crates/melt-ui/src/pin.rs`).
9. The Blueprint Anthropic adapter, if Platform is the first customer. The engine's upstream is OpenAI-compatible, the same as Dave's (`blueprint/docs/decisions.md:36`). `blueprint/engine/anthropic.ts` (254 lines) exists for Claude Code as a client. It adds a second error format, a second streaming format, and a beta-header list to keep current. Keep it only if a named customer uses Claude Code against the engine.

**What should not be merged.** The JavaScript validator interprets the whole schema. The Rust one checks six facts (SUITE-5). Merging toward the Rust one would lose the schema guarantee.

## Security findings

### SUITE-1 (P1, CONFIRMED): the vouched agent name is public, so any client can claim it

**Evidence.** `studio/studio/server-ext.ts:503-510` accepts a privileged join when the token matches or when `isVouched(ctx.session, ctx.actor)` holds. The actor is the string the client sent. The agent joins with role `editor` (`studio/studio/bin/studio.ts:175`), so its name appears in `presence` (`studio/server/session.ts:272`), which every member receives, watchers included. `list-sessions` returns the same presence to a client that has not joined (`studio/studio/server-ext.ts:536`, `:753`).

**Scenario.** A client with no token sends `list-sessions`. It reads `agent-<12 hex>` from the reply. It joins that session with that actor and role `operator`. The gate treats it as vouched. It can now `spec-op`, `steer` the agent, `commit`, and `fork` (which returns a fresh token).

**Remedy.** Vouch a connection, not a name: hand the agent a one-time secret out of band, or exclude vouched actors from every outbound frame and refuse a second connection under a vouched name.

### SUITE-2 (P1, CONFIRMED): publishing rewrites the authority baseline

**Evidence.** The default publish name is `baseline` (`studio/studio/bin/studio.ts:67`). The generate loop writes the agent's spec there (`:229`). An operator `commit` writes the live session spec there (`:290`). `publishFixture` checks the path only (`studio/agent/publish.ts:49`). Every new session reads `baseline.json` from disk (`studio/server/hub.ts:110`, `studio/server/index.ts:299`, `studio/server/session.ts:200`) and freezes `roles` and `actions` from it (`session.ts:218`).

**Scenario.** A prompt-injected agent emits a schema-valid spec whose `roles` grant `watch` the `save`, `steer` and `publish` actions. The run publishes it. The next session, or the next fork, freezes that as authority. A tokenless join is downgraded to `watch`, which now holds every capability. `chord/frames.md:467-471` calls the frozen baseline the central invariant. Publish defeats it.

**Remedy.** Refuse a publish whose `roles` or `actions` differ from the pinned baseline, or load authority from a file that publish can never write.

### SUITE-3 (P2, CONFIRMED): neither server checks the WebSocket Origin

**Evidence.** `studio/server/index.ts:311-324` upgrades any request to `/ws`. `studio/chord-server-rs/src/server.rs:123-125` does the same. Neither reads the `Origin` header.

**Scenario.** The operator runs Studio on loopback. The operator opens any web page. That page opens `ws://127.0.0.1:<port>/ws`. Browsers allow this. With the vouch finding (SUITE-1) the page takes operator rights on a loopback-only Studio.

**Remedy.** Reject an upgrade whose Origin is not the server's own origin.

### SUITE-4 (P2, CONFIRMED): the demo path hands the role to the browser

**Evidence.** `melt/examples/web-reference/src/lib.rs:377-390` returns `role` and the Chord socket address to the signed-in page. The page passes it to the join (`web/src/components/chordScreen.ts:65`). The Rust server binds whatever role the join names (`studio/chord-server-rs/src/server.rs:248-253`). It has no join seam at all.

**Scenario.** A user whose session holds `viewer` opens the browser console. The user opens the Chord socket and joins with role `editor`. The server grants `entity.save`. A client with no Melt session can do the same, because the socket checks nothing.

**Why P2.** Platform's hosted action path checks the role server-side in `melt-ui`. This becomes P1 the day a tenant can reach a Chord socket.

**Remedy.** Have the app mint a signed join ticket that carries session, actor and role. Have the server verify it.

### SUITE-5 (P2, CONFIRMED): the Rust `schema-valid` gate does not validate the schema

**Evidence.** `studio/chord-server-rs/src/lib.rs:144-213` checks four required keys, the version, a non-empty `entities` array, `surfaces.desktop`, component names, and capability names. It never checks `additionalProperties`, the banned control-flow keys (`chord/schema.json:194-214`), prop value types, or any pattern. Vamp's `schema-valid` check calls it (`studio/chord-server-rs/src/vamp.rs:150`). The JavaScript validator interprets the full schema (`studio/chord-runtime-js/validator.js:82-190`).

**Scenario.** A surface node carries `"script": "..."` and a nested object in `props`. `vamp-publish` passes it and writes it as a version of record. The Alpine client then rejects it and draws the fallback. The gate that says "only a checked surface reaches a customer" passed a spec the contract forbids.

**Remedy.** Validate against `schema.json` with a real JSON Schema library in the Rust gate, and add reject vectors for a banned key and an extra property.

### SUITE-6 (P2, CONFIRMED): frames and queues are unbounded, and `nav` is open to watchers

**Evidence.** Neither server sets a message size limit (no `maxPayload` in `studio/server/index.ts:311`, no `max_message_size` in `studio/chord-server-rs/src/server.rs:123`). The Rust server queues outbound frames on an unbounded channel per connection (`server.rs:137`, `session.rs:278`). `nav` skips the gate (`session.rs:332`) and stores any string as `docId` and `headingId`. Every operation rebroadcasts the full state.

**Scenario.** A tokenless watcher sends `nav` with a 50 MB `headingId`. The server stores it. Every later frame to every member carries it. A member that reads slowly grows an unbounded queue. The same watcher can also move every editor's shared cursor at will, though `chord/frames.md:69` calls `watch` observe-only.

**Remedy.** Cap inbound frames at a few hundred kilobytes, bound the outbound queue and drop the slow connection, and deny `nav` to `watch`.

### SUITE-7 (P1, CONFIRMED path, extraction not executed): Blueprint rule text reaches every caller

**Evidence.** `blueprint/engine/core.ts:203-211` puts the retrieved rules' full text in a system message. `core.ts:308` sends it ahead of the caller's own system text and tools. The model's answer returns to the caller unfiltered (`blueprint/engine/serve.ts:195-209`). The rule IDs return in a header (`serve.ts:158`). The only disclosure control is on the upstream (`core.ts:170-176`). `blueprint/LICENSE:6` says rule text is never disclosed.

**Scenario.** A caller with the bearer token asks, topic by topic, for the grounding text verbatim, or defines a tool and asks the model to pass the text as its argument. Each request yields two rules. A loop over the catalog's vocabulary yields the catalog. I did not run a model, so the model's compliance is assumed. No code stands in the way.

**Remedy.** Decide who the caller is. If the caller may not hold rule text, send rule IDs and a short paraphrase only, or refuse answers that reproduce a rule beyond a length bound, and rate-limit distinct rule IDs per token.

### SUITE-8 (P2, CONFIRMED for the engine, PLAUSIBLE for the evaluator): an empty rule set starts and passes

**Evidence.** `blueprint/engine/core.ts:189-191` builds the index from whatever `rules/` holds. A missing directory yields no rules without an error (`blueprint/tooling/py.ts:356-358`). The index pin is optional (`blueprint/engine/serve.ts:82-83`). With no match the engine tells the model "No rule matched this request" (`core.ts:209`) and answers anyway. `blueprint/evaluate_rules.ts:99-102` lists unevaluated rules from the same glob, so a snapshot with no rules reports nothing unevaluated.

**Scenario.** `BLUEPRINT_ENGINE_RULES` points at a release directory whose `rules/` was not copied. The engine starts. Every answer is ungrounded and still carries the engine's provenance headers. I did not trace the evaluator's retired-terms check on an empty tree.

**Remedy.** Refuse to start when the index holds zero rule records, and make the index pin required outside tests.

### SUITE-9 (P2, CONFIRMED): a Sharp changeset chooses its own gate

**Evidence.** `crates/sharp/src/land.rs:636` gates the projection's tree, which is the branch merged over the target. `land.rs:271` loads `.sharp/policy.toml` from that tree. `land.rs:155-160` takes the gate command from it. `land.rs:403` discovers veto hooks in the checked-out candidate. `land.rs:346` runs the command with the lander's environment and no sandbox.

**Scenario.** An agent's changeset sets `[gate] command = "true"` and deletes `.sharp/hooks/pre-merge/veto`. `sharp land` reports the gate passed. A changeset can instead set the command to any program in its own tree, which then runs as the lander.

**Remedy.** Read policy and hooks from the target tip, never from the candidate, and run the gate in the FastEnv or flowd sandbox.

### SUITE-10 (P2, CONFIRMED configuration, execution not run): semantic merge starts rust-analyzer with build scripts on

**Evidence.** `crates/sharp/src/semantic_merge.rs:501-512` starts the client and sets no options. The default is an empty object (`crates/sharp/src/rust_analyzer_client.rs:179`). Symbol selection turns build scripts and proc macros off (`crates/sharp/src/symbol_graph.rs:1219-1224`), which shows the risk is known. rust-analyzer runs both by default.

**Scenario.** A branch adds a `build.rs`. A semantic merge of that branch loads the workspace. rust-analyzer runs the build script on the host as the merging user.

**Remedy.** Move the four hardening options into `RustAnalyzerClient::new` as the default.

### SUITE-11 (P2, CONFIRMED): one Nexum search has no workspace filter

**Evidence.** `crates/nexum/src/query.rs:584-650` filters `edge_semantic_search` by `corpus_id` only. Its options struct has no `workspace_id`. The other three searches bind one, and the module says every query does (`query.rs:105`). The only schema left has no row level security (`crates/nexum/seed/schema.sql:571`).

**Scenario.** A caller in workspace A passes a corpus ID from workspace B. The query returns B's block content and document titles.

**Remedy.** Add `workspace_id` to `EdgeSemanticOptions` and to the `WHERE` clause, with a two-workspace test.

### SUITE-12 (P3, CONFIRMED by reading): the two servers are not byte-compatible

1. `patch` as an array. TypeScript accepts it and broadcasts (`studio/server/session.ts:373`). Rust answers `bad-patch` (`studio/chord-server-rs/src/session.rs:371`).
2. `docId` as an object or array. TypeScript renders `[object Object]` or `1,2`. Rust renders JSON text (`session.rs:115`).
3. A seed name such as `a/../../b`. TypeScript normalizes it to `b`. Rust drops the parent segments and resolves `a/b` (`studio/chord-server-rs/src/path_contain.rs:27-45`).

**Remedy.** Add shared frame vectors for these, or drop the byte-compatibility claim.

### SUITE-13 (P3, CONFIRMED): `surface.promote` cannot succeed

**Evidence.** `studio/chord-runtime-js/store.js:325-326` sends a `spec-op` with `promote` and no `spec`. Both servers answer `bad-spec` or `denied` for that frame. No server reads `promote`.

**Remedy.** Delete the capability and the client method, or define the operation.

### SUITE-14 (P3, PLAUSIBLE): Wham action buttons are keyed by label and order

**Evidence.** `melt/examples/wham-demo/src/lib.rs:464-467` calls `ui.button(label)` and emits the block's action ID. It pushes no ID. `wham/crates/ui-core/src/ui.rs:2607-2613` separates equal labels by occurrence order.

**Scenario.** Two actions share the label "Delete". A server push removes the first block between press and release. The second button inherits the first one's ID. The release fires the other record's action. I did not trace the press and release logic of `button`.

**Remedy.** Push the action ID before drawing the button.

### SUITE-15 (P3, CONFIRMED): the operator token rides in a URL

**Evidence.** `studio/studio/bin/studio.ts:106` builds `app.html?session=...&token=...`. The same line is printed to the terminal (`:408`).

**Scenario.** The token lands in browser history, in a proxy log under `--public` (plain `ws`, `studio.ts:360`), and in terminal scrollback.

**Remedy.** Pass the token in the URL fragment, read it once, then clear it.

### Checked and found sound

- No HTML injection sink in the Alpine client. `studio/chord-client-js/primitives.js:24-34` writes text nodes and fixed attribute names only. web-reference uses the CSP build of Alpine with no `unsafe-eval` (`melt/examples/web-reference/src/lib.rs:463-472`).
- No prototype pollution write. `Store.resolve` only reads (`studio/chord-runtime-js/store.js:260-279`). The role lookup rejects non-array values (`studio/server/session.ts:129-131`).
- The Blueprint client token compare is constant-time on hashes (`blueprint/engine/serve.ts:113-117`). Secret files must be mode 0600 (`serve.ts:51-57`). The body limit holds (`serve.ts:137-141`).
- The Studio agent subprocess runs with no tools beyond a named `Read` list (`studio/agent/keyless-cli.ts:160-163`).
- `evals/` holds no executable grader, so nothing there can be gamed today. Its own spec calls the keyword fallback "easy to fool".

## Status of the 2 November findings

- The redirect finding (PROD-02): fixed. `blueprint/engine/upstream.ts:134` sets `redirect: "error"`, and `:141` refuses any 3xx status.
- The rejoin finding (PROD-04): fixed on both servers. `studio/chord-server-rs/src/session.rs:526-528` detaches the old session under the registry lock, and `:288` keeps one handle per connection. `studio/server/hub.ts:141` does the same. `chord/conformance/vectors/membership/single-session-membership.json` pins it. The rule is still missing from the text of `chord/frames.md`.
- The Nexum concurrent insert scout: fixed. `crates/nexum/src/runtime_signal_projection.rs:127-129` inserts with `ON CONFLICT DO NOTHING`, and `crates/nexum/seed/schema.sql:610-612` adds the unique index.

## What I did not check

- I ran nothing. No finding was reproduced on a live server or model.
- `melt-ui`'s validator and action service. They belong to the Melt chapter. I do not know whether its validator is full or a subset like the Rust one.
- Whether a deployed rust-analyzer honours repo-level `.cargo/config.toml` during symbol selection. That path may run a repo-chosen `rustc` even with build scripts off.
- Sharp's merge algorithms, transport, and mono view. Nexum ingest, embedding inputs, and the decision and causal chains beyond noting they carry no workspace filter in non-test code.
- Wham's renderer, text input, and the two other ship stoppers in `wham/critique.md`.
- The TypeScript Vamp gates and journeys in detail, the MCP server, and the Studio browser pages beyond their token handling.
- `blueprint/engine/openai.ts` and `anthropic.ts` field by field, and `blueprint/engine/decide.ts`.
- `platform/src/blueprint.rs`, which decides how an audit result reaches a customer.

In one sentence: the core protocol is small and its server is tested, yet the Studio token gate has two confirmed bypasses, Blueprint leaks rule text to callers, and most of the appliance-era code in this area has no consumer.
