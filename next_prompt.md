# Next steps — Superfield Studio (plan tracker + continuation prompt)

Source of truth: `CONTRACTS.md` (§1 layout, §1.1 framework/tooling boundary, §5 wire
protocol, §8/§10 studio + security) and `docs/architecture.md` (Decisions 16–19, C17–C18).
Feature work lands on **`feat/studio-harness-driver-watch`**.

## Status — through Phase 4

Phases 1–2, the framework/tooling restructure, and Phases 3–4 are built, verified, and
committed on `feat/studio-harness-driver-watch`. **Suite: 108 tests / 8 files green;
flagship e2e + `npm run eval` pass** at every checkpoint below.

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
- **3d — DEFERRED** (DOM picker): operator-convenience UI producing `annotate` targets;
  nothing consumes `annotate` yet and it needs an iframe app-host (overlaps Phase 6).
  Revisit with Phase 6, or once annotations are folded into generation context.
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

## Remaining plan (each step = build → verify → commit its own checkpoint)
- **Phase 5 — multi-session (IN PROGRESS).** `--tasks <manifest>` + `--concurrency <n>`
  (CONTRACTS §10 CLI; Decision 18/19): run many prompts as concurrent sessions, each with
  its own token, watch URL, and steer loop. Per-session frame/intent isolation already
  holds (`test/studio-ext.test.ts`). Split into two checkpoints:
  - **5a — manifest + concurrency + multi-session bringup.** New `studio/tasks.ts` (pure,
    unit-tested): `parseManifest` (JSON array | `{tasks:[...]}` | JSONL; each task carries a
    `prompt`/`promptFile`, optional `id`/`label`/`publishName`/`publish`; loud on malformed)
    + `mapWithConcurrency` (bounded pool, settles all, never rejects). Refactor `studio.ts`'s
    per-session work into a reusable `runSession(ctx, task)` (openActor → screencast →
    generation loop → publish → steer loop → intent subscription); single `--prompt` mode
    becomes a 1-task list through the SAME path. All tokens/vouches registered in
    `start({configure})` before listen (no unauthenticated window, §10). Print one
    live/watch/preview URL block per session.
    - **Scope decision:** one active PROJECT per studio run (the server has a single
      `fixturesDir`); tasks vary the PROMPT, not the project. `--concurrency` bounds
      concurrent initial GENERATION (the rate-limited CLI calls); each session then stays
      live+steerable. The bound is logged (no silent cap, test-coverage policy).
  - **5b — registry liveness + watch switcher.** `studio/web/watch.html` gains a session
    switcher populated by polling `list-sessions` (§5) on the watch socket; selecting a
    session cleanly reconnects the watch ws to the new session and repoints the live/preview
    links. Poll-based liveness (subscribe-push deferred as an optional optimization).
- **Phase 6 — isomorphic wrapper + publish-back.** One studio app wrapper (`studio/web`)
  toggling live vs checkpoint-seeded sessions — replace the `?session-preview` convention
  with real sessions seeded via the join `seed`. Operator-gated `commit` intent →
  `studio/bin` publishes via `agent/publish.ts` (the server never writes fixtures, C15).
  Natural home to revisit **3d (the DOM picker)**.

## How to work
- Continue checkpoint-by-checkpoint; commit each verified slice.
- For security-sensitive slices (subprocess, auth, wire), run the adversarial multi-agent
  review (say **"ultracode"**) before committing — it caught the auth-window + symlink
  issues during the restructure and confirmed 3c clean.
- Dev run: `bun run studio --prompt-file examples/markdown-editor/prompt.md` (loopback;
  `--public` for LAN). Watch at `/studio/watch.html?session=studio`; the operator `live`
  URL carries the printed token.
