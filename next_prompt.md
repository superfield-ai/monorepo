# Next steps — Superfield Studio (plan tracker + continuation prompt)

Source of truth: `CONTRACTS.md` (§1 layout, §1.1 framework/tooling boundary, §5 wire
protocol, §8/§10 studio + security) and `docs/architecture.md` (Decisions 16–19, C17–C18).
Feature work lands on **`feat/studio-harness-driver-watch`**.

## Status — Operator studio interactions phase shipped

Phases 1–2, the framework/tooling restructure, Phases 3–6, and the **Operator studio
interactions** phase (Phase 3d + all former wrap-up candidates) are built, verified, and
committed on `feat/studio-harness-driver-watch`. **The flagship e2e + `bun run eval` pass** at
every checkpoint below.

> **Plan of record:** upcoming and outstanding work is tracked in **GitHub Plan issue #1**, not
> in this file. `next_prompt.md` is a historical checkpoint tracker; issue #1 is authoritative
> for what ships next. The Operator studio interactions phase — dev-scout issue #8 (merged as
> PR #9) plus feature issues #2–#6 (merged as PRs #10–#14) — is fully realized and recorded
> below; do not treat anything here as pending work.

_Re-verified 2026-07-01 at HEAD `2719792` (clean tree, taken before the Operator studio
interactions phase merged): `bunx tsc --noEmit` exits 0; `SF_LLM_PROVIDER=off bunx vitest run` →
141 passed / 11 files, flagship e2e green._

**Operator studio interactions — Phase 3d + wrap-up (realized):**
_Scout `dce59f5` (dev-scout issue #8 → PR #9) stubbed the integration seams; the five feature
slices below landed on those seams. Recorded in GitHub Plan issue #1._
- **DOM element picker** `8f391a2` (issue #2 → PR #10) — operator "Pick element" toggle in
  `studio/web/app.html`: while armed, clicking a node in the same-origin app iframe computes a
  stable target ref and sends `{t:'annotate', session, target, text}` over the existing operator
  socket. The viewer stays read-only (C6 / PRD §4); the token stays in the parent page.
- **annotate → steered generation** `076af81` (issue #3 → PR #11) — the intent consumer folds
  `target` + `text` into a steer string via a pure, offline-unit-tested helper and re-runs
  generation through the `foldSteer` DATA-ONLY block (§8). Non-authoritative (C6): annotate
  re-runs generation, never mutates authoritative state. The shipped consumer lives in
  `studio/intent-dispatch.ts` `dispatchStudioIntent` (not `bin/studio.ts`'s `onIntent`).
- **chat transcript panel** `8f01b39` (issue #4 → PR #12) — `chat` intents surface in a visible
  operator↔agent transcript in the studio shell.
- **checkpoint mtime/size** `0e2e7dc` (issue #5 → PR #13) — `list-checkpoints` mtimes/bytes are
  surfaced in the wrapper version-of-record picker.
- **new session from checkpoint** `c4b8f62` (issue #6 → PR #14) — operator affordance to start a
  fresh editable live session seeded (join `seed`) from a checkpoint version of record.

**Phase 6 — isomorphic wrapper + publish-back (realized):**
- **6a** `94c05f6` — the fabric store/runtime carry the two framework join wire fields the
  isomorphic model needs: optional `seed` (version-of-record ref) + `token` (privileged
  gate, §10). Sent ONLY when set, so an unseeded/un-tokened join is byte-identical to the
  framework default. `testkit/harness.openActor` accepts optional seed/token; offline
  `test/store.test.ts` asserts the join frame.
- **6b** `fab8628` — publish-back: `studio/publish-loop.ts` (`spawnPublishOnCommit`, serialized
  commits, error-isolated, unit-tested) subscribes to the operator `commit` intent and
  publishes the session's CURRENT authoritative spec via `agent/publish.ts` — the server
  never writes fixtures (C15). `bin/studio.ts` wires it per session; commit may carry an
  optional version-of-record `name`.
- **6c** `a3e7173` — `studio/web/app.html`: the isomorphic wrapper embeds the real framework
  app (iframe, viewer) and toggles live vs any `list-checkpoints` version of record (each a
  fresh session seeded via join `seed`). One operator control socket joins the live session
  with the token and sends steer + commit; the token never enters the iframe URL. Retired
  the `?session-preview` hack (watch link + printed URLs now point at the wrapper). Verified
  live in headless Chromium (embed live → list checkpoints → reseed a checkpoint session
  rendering the seeded spec → operator steer+commit land on the bus).

**Phase 5 — multi-session (realized):**
- **5a** `4ea1dcc` — `studio/tasks.ts` (pure, unit-tested): `parseManifest` (JSON array |
  `{tasks:[]}` | JSONL; loud on malformed) + `mapWithConcurrency` (bounded, order-
  preserving pool that settles all, never rejects). `studio.ts` refactored so per-session
  work is a reusable `runSession(ctx, task)`; single `--prompt` mode is a 1-task list
  through the SAME path. All tokens/vouches registered in `start({configure})` before
  listen (§10); one live/watch/preview URL block per session; `--concurrency` bounds
  concurrent initial generation; a failed session is captured + reported LOUDLY (exit 1)
  without aborting the batch. One active project per run (single `fixturesDir`, §1) —
  tasks vary the prompt, not the project. Verified: 2-task manifest smoke boots two
  isolated sessions end-to-end.
- **5b** — watch-page session switcher + registry liveness: `studio/web/watch.html` polls
  `list-sessions` (§5) on the watch socket, renders a `#sessionPicker`, and switches
  sessions client-side (clean ws reconnect → rejoin → server replays the cached frame via
  `onJoin`; live/preview links repoint). Stale-socket guard prevents a prior session's
  frame painting over the new one. Verified live in a headless browser (populate + select
  + switch-repaint).

**Restructure (realized + adversarially reviewed):**
- **R1** `7c9a5f8` — `server/` split into the pure framework core `session.ts` + `hub.ts`
  with the single `hub.use(ext)` seam (`beforeJoin`/`onJoin`/`onLeave`/`handle`); studio
  concerns (screencast relay, registry, token auth) → `studio/server-ext.ts`; studio tests
  → `test/studio-ext.test.ts`.
- **R2** `1d348b3` — `fabric/watch.html` → `studio/web/`, `bin/studio.ts` →
  `studio/bin/`; framework gains a generic `staticMounts` capability serving `studio/web`
  at `/studio/` (no studio-specific code in the core).
- **R3** `253dbba` — `harness/` + `eval/` folded into the `testkit/` library; the flagship
  scenario → `examples/markdown-editor/tests/` (`flagship.ts` runner + `flagship.test.ts`);
  vitest collects `examples/**/*.test.ts`.
- **Review fixes** `8f538fa` — `start({configure})` arms the auth gate before the socket
  listens (closes an unauthenticated window); realpath symlink-hardening on all static
  resolvers; `netinfo.ts` → `studio/`; doc `.js`→`.ts` drift corrected.

**Interactive features (Phase 3–4):**
- **3a** `b4aefa2` — side-channel intent bus (`chat`/`steer`/`annotate`/`commit`):
  token-gated, non-authoritative; `onIntent`/`intentsFor` on the studio ext.
- **3b** `f26c8ed` — capability matrix: `reviewer`/`operator` roles + `studio.steer`/
  `studio.publish` (whitelisted in `fabric/registry.js`); intents gated by specific
  capability; the human `live` URL joins as `operator`.
- **3c** `f33df75` — steer-driven loop: `foldSteer` (delimited DATA-ONLY block, §8),
  `AbortSignal` through `generateSpec`→`runAgentCLI`→`runCli`, `spawnAgentForSession`
  abort+restart. (Reviewed: 0 confirmed findings.)
- **3d — SHIPPED** (DOM picker + annotate→steer fold): once the isomorphic iframe app-host
  (Phase 6) existed, 3d landed in the Operator studio interactions phase — `8f391a2` (issue #2 /
  PR #10) adds the operator DOM picker producing `annotate` targets against the same-origin app
  iframe, and `076af81` (issue #3 / PR #11) folds `annotate` into steered generation. See the
  "Operator studio interactions" realized section above.
- **4a** `1b1dc34` — `agent-stream`/`agent-log` relay to ALL watchers (§8 accepted leak) +
  a CoT/activity panel in the watch shell (untrusted agent text rendered as text nodes).
- **4b** `5ca31c8` — streaming stream-json runner: shared `spawnAndCollect`, `runCliStream`,
  `parseClaudeStreamLine`, `runAgentStream` (claude stream → token/cot events; degrade to
  one-shot; abort never degraded); the bin streams both initial and steered generation.

## Invariants to keep at every step
- **C17 — framework/tooling boundary.** No tooling UI in `fabric/`; no studio concerns in
  `server/`. Studio composes via `hub.use(ext)` (wire) and `staticMounts` (HTTP); it *uses*
  the fabric, never *is* it.
- **C6 — sole authority.** `Session.authority` is frozen from `baseline.json`. Side-channel
  intents (chat/steer/annotate/commit) never mutate or broadcast authoritative state — only
  `spec-op`/`doc-op` do, checked against the frozen baseline. Steering re-runs generation;
  the agent injects via its own authority.
- **Security (§8/§10, C18).** Bind loopback by default (`--public` = 0.0.0.0); per-session
  token gates privileged roles (else downgraded to `watch`); the studio agent authenticates
  via a server-side vouch; CoT streams to all watchers (accepted exfiltration); full tools
  (no sandbox), wire-derived text folded into a delimited DATA-ONLY block; arm the gate
  before listening (`start({configure})`).
- **Tests.** Offline + deterministic, loud-skip (no `skip`; `passWithNoTests:false`). Verify
  every step with `bunx tsc --noEmit` + `SF_LLM_PROVIDER=off bunx vitest run`; the flagship
  e2e must stay green.

## Remaining plan
Nothing pending is tracked in this file. **Outstanding and upcoming work lives in GitHub Plan
issue #1**, the authoritative plan of record for phase execution. Every slice that used to be
listed here — Phase 3d (the DOM annotation picker and the annotate→steer fold) and all three
former "wrap-up candidates" (the operator↔agent chat transcript, `list-checkpoints` mtime/size
in the wrapper picker, and the "new session from checkpoint" affordance) — has shipped and is
recorded in the realized sections above (issues #2–#6, PRs #10–#14). Consult issue #1 for what
comes next; do not treat anything in this document as live work.

## How to work
- Continue checkpoint-by-checkpoint; commit each verified slice.
- For security-sensitive slices (subprocess, auth, wire), run the adversarial multi-agent
  review (say **"ultracode"**) before committing — it caught the auth-window + symlink
  issues during the restructure and confirmed 3c clean.
- Dev run: `bun run studio --prompt-file examples/markdown-editor/prompt.md` (loopback;
  `--public` for LAN). Watch at `/studio/watch.html?session=studio`; the operator `live`
  URL carries the printed token.
