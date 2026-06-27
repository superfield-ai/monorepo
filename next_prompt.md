# Next steps — Superfield Studio

Continuation prompt. Decisions are registered in `CONTRACTS.md` (§1 layout, §1.1 boundary,
§5 wire protocol, §8/§10 studio + security) and `docs/architecture.md` (Decisions 16–19,
C17–C18). Honor those as the source of truth. Branch: `feat/studio-harness-driver-watch`.

## Where we are

- **Built (committed):** Phases 1–2 of the interactive studio in the *current flat layout* —
  isomorphic `Session` split (authority always frozen from baseline), session registry,
  per-session token auth (loopback default + `--public`), screencast watch with frame
  replay-on-join, and the agent-interface logging + offline tests. Suite green; flagship e2e
  passes. Latest checkpoint commit: `35dd783` (plus the doc-registration commit to follow).
- **Agreed but NOT yet done:** the framework/tooling restructure and Phases 3–6.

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

### Restructure (do first — realizes the framework/tooling separation)
- **R1 — server split.** Purify `server/` to the framework core; extract a `hub.use(ext)` seam
  (`beforeJoin`/`onJoin`/`onLeave`/`handle`). Move the P1–2 studio concerns (screencast relay,
  session registry, token auth) into `studio/server-ext.ts` composed onto the hub. Relocate the
  studio-specific tests to a studio test file. (Detailed spec was drafted; re-derive from
  CONTRACTS §1.1 + §5.)
- **R2 — studio web + bin.** Create `studio/web/` and move `fabric/watch.html` → `studio/web/`;
  move `bin/studio.ts` → `studio/bin/studio.ts`; serve `studio/web` from the studio (not the
  framework server). Update `package.json` scripts.
- **R3 — testkit + example scenario.** Fold `harness/` + `eval/` into a `testkit/` fabric-testing
  library (harness driver, capture, screencast capture, gates/heuristics/judge/report, journey
  helpers). Move the markdown-editor scenario (`eval/flagship.ts`) into
  `examples/markdown-editor/tests/flagship.test.ts`, importing testkit. Update `vitest.config`
  to collect `examples/**/*.test.ts`.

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
