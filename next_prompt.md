# Next steps — Superfield Studio

Continuation prompt. Decisions are registered in `CONTRACTS.md` (§1 layout, §1.1 boundary,
§5 wire protocol, §8/§10 studio + security) and `docs/architecture.md` (Decisions 16–19,
C17–C18). Honor those as the source of truth. Branch: `feat/studio-harness-driver-watch`.

## Where we are

- **Built (committed):** Phases 1–2 (isomorphic `Session` split with authority frozen from
  baseline, session registry, per-session token auth, screencast watch with frame replay,
  agent-interface logging) **and the full framework/tooling restructure R1–R3**, now realized
  in the target layout and adversarially reviewed:
  - **R1** (`7c9a5f8`) — `server/` split into pure `session.ts` + `hub.ts` with the
    `hub.use(ext)` seam; studio concerns (screencast relay, registry, token auth) in
    `studio/server-ext.ts`; studio tests in `test/studio-ext.test.ts`.
  - **R2** (`1d348b3`) — `studio/web/watch.html` + `studio/bin/studio.ts`; framework gains a
    generic `staticMounts` capability serving `studio/web` at `/studio/` (no studio code in core).
  - **R3** (`253dbba`) — `harness/` + `eval/` folded into the `testkit/` library; flagship
    scenario in `examples/markdown-editor/tests/` (`flagship.ts` runner + `flagship.test.ts`);
    `vitest.config` collects `examples/**/*.test.ts`.
  - **Review fixes** (`8f538fa`) — closed an unauthenticated-window via a `start({configure})`
    hook (gate armed before listen); symlink-traversal hardening (realpath containment) on all
    static resolvers; moved `netinfo.ts` into `studio/`; doc drift (`.js`→`.ts`) corrected.

  Suite green (73 tests, 7 files); flagship e2e + `npm run eval` pass. **Latest commit: `8f538fa`.**
- **NOT yet done:** Phases 3–6 (the interactive features) — start here.

## Invariants to keep at every step

- **Framework vs tooling (C17):** tooling UI never in `fabric/`; studio server concerns never
  in `server/Session` — they compose via `hub.use(ext)`. The studio *uses* the fabric; it is
  not the fabric.
- **C6:** `Session.authority` is frozen from `baseline.json`; chat/steer/annotate/commit never
  mutate authoritative state and never broadcast it. Only `spec-op`/`doc-op` mutate state.
- **Security model:** bind `127.0.0.1` by default (`--public` for `0.0.0.0`); per-session token
  gates write/steer/publish; CoT streams to all watchers (accepted leak); full tools (no
  sandbox) with wire-derived text folded into a delimited DATA-ONLY block; multi-session via
  `--tasks` + `--concurrency`; operator-gated publish-back.
- **Tests:** offline + deterministic, loud-skip (no `skip`; `passWithNoTests:false`). The
  flagship e2e must stay green. Verify every step with `bunx tsc --noEmit` +
  `SF_LLM_PROVIDER=off bunx vitest run`.

## Plan (each step its own verified, committed checkpoint)

### Restructure (DONE ✅ — realizes the framework/tooling separation)
The restructure (R1–R3) + adversarial review fixes are committed and green; see "Where we are"
above for commit hashes. The repo is now in the target layout: pure framework core
(`fabric/` + `server/` with the `hub.use(ext)` seam), `testkit/` library, `studio/` shell
(`server-ext.ts` + `web/` + `bin/` + `netinfo.ts`), and per-example scenarios under
`examples/<name>/tests/`. Phases 3–6 build into this structure.

### Progress on the interactive features
- **3a (intent bus) — DONE** (`b4aefa2`): chat/steer/annotate/commit on the studio ext, token-gated, non-authoritative.
- **3b (capability matrix) — DONE** (`f26c8ed`): reviewer/operator roles + studio.steer/studio.publish.
- **3c (steer-driven loop) — DONE** (`f33df75`): foldSteer delimited DATA-ONLY block, abort+restart, spawnAgentForSession.
- **3d (DOM picker) — DEFERRED**: operator-convenience UI that only produces `annotate` targets; nothing consumes
  `annotate` yet and it needs an iframe app-host to run (overlaps the Phase 6 wrapper). Revisit alongside Phase 6,
  or once annotations are folded into generation context. Low ROI before then.
- **Phase 4 (streaming CoT) — DONE**: 4a (`1b1dc34`) agent-stream/agent-log relay to all watchers + CoT panel in
  the watch shell (XSS-safe text nodes); 4b (`5ca31c8`) stream-json runner (runCliStream/runAgentStream) emitting
  token/cot deltas, degrading to one-shot, abort-safe, wired into initial + steered generation.

### Next: Phase 5 (multi-session) — `--tasks` manifest + `--concurrency` pool; registry liveness; watch-page switcher.

### Then the interactive features (into the new `studio/` structure)
- **Phase 3 — interactive core.** chat/annotate/steer/commit side-channel intents on the studio
  ext (token-gated, non-authoritative); the baseline capability matrix (steer/publish + a
  reviewer/operator role; update `fabric/schema.json` if the validator would reject it);
  steer-driven studio loop (`foldSteer` delimited data-only block, abort+restart via
  AbortSignal, `spawnAgentForSession`); a shadow-DOM-aware DOM-element picker + store
  side-channel in the studio web shell. Picker opt-in/inert so the flagship is unaffected.
- **Phase 4 — streaming CoT.** `claude --output-format stream-json` line-emitting runner +
  parsers (degrade to one-shot); relay `agent-stream` to all watchers; CoT panel in the shell.
- **Phase 5 — multi-session.** `--tasks` manifest + `--concurrency` pool; registry liveness
  (poll now, optional subscribe-push); watch-page session switcher.
- **Phase 6 — isomorphic wrapper + publish-back.** One app wrapper that toggles live sessions and
  checkpoint-seeded sessions (replacing the `?session-preview` convention with real seeded
  sessions); operator-gated `commit` so a steered preview becomes the version of record.

## Suggested execution

Run each step as a small build → verify(tsc + full suite, flagship green) → fix workflow, commit,
then proceed. Start with **R1**.
