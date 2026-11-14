# Decisions

Blueprint's decisions log. Each entry names the step of "Buy versus build" in section 3 of the root's `docs/engineering-strategy.md` that decided it.

## YAML parser: the `yaml` package, 28 October 2026

`blueprint-tooling-to-bun-typescript` moved Blueprint's tools from Python and PyYAML to TypeScript run with bun. The tools need a YAML parser.

- **Bought, not built (steps 4 and 5).** A YAML parser is inert computation bound to a public spec. It holds no state and brings no schema, clock, identity, or trust model, so steps 1 to 3 do not apply. Step 5 says to import a mature, small, widely used implementation and never hand-write it.
- **The choice.** The `yaml` package, pinned to 2.8.3 in `bun.lock`. It has no dependencies, implements YAML 1.1 and 1.2, and gives each node its source range. The CI image and the agent sandbox install it at `/opt/blueprint-tooling` and put it on `NODE_PATH`, because the CI job has no egress.
- **Not chosen: bun's built-in `Bun.YAML`.** It needs no package, but it reads YAML 1.2 only and gives no source positions. PyYAML reads YAML 1.1, so `yes` is a boolean, `0777` is octal, and an unquoted date is a date. Reading the same rules as YAML 1.2 would change the export's bytes. The retired-terms check reports the line of each finding, which needs node positions.
- **What is built on top.** `tooling/pyyaml.ts` gives the parser PyYAML's SafeLoader types: its implicit resolver patterns and constructors, copied from PyYAML 6.0. `tooling/py.ts` reproduces the Python behaviour the tools printed with, such as `json.dumps` and `repr`. They are a layer over the bought parser, not a parser. `tests/parity.test.ts` holds both to output the retired Python tools wrote.

## Known differences from the Python tools, 28 October 2026

The bun tools print the same bytes and exit with the same status as the Python tools for valid rules. `tests/parity.test.ts` checks this on the fixture trees, and the live catalog matched on the day of the port. These differences remain, and none changes the output for a rule file that parses:

- A file that does not parse fails in both, with this parser's message instead of PyYAML's. A crash prints bun's error instead of a Python traceback. The exit status is the same.
- The `!!binary`, `!!set`, `!!omap` and `!!pairs` tags are refused. PyYAML read them. No rule file uses them.
- Options are not matched by prefix, so `--js` is not `--json`. A usage error still exits 2.
- `generate_changelog.ts` appends the new entry instead of rewriting the file. It refuses a changelog whose last top-level key is not `entries`, and an entry string with a space that is too long for PyYAML to keep on one line. The Python tool rewrote the whole file in PyYAML's layout.
- `web/serve.ts` sees request paths after bun has resolved `.` and `..` segments, so `/../web/index.html` serves `web/index.html` where `serve.py` answered 403. An encoded traversal (`%2f..`) is still refused, and no request reaches a file outside `blueprint/`.

## Evaluation harness: built, nothing imported, 28 October 2026

`platform-architecture-evaluation-baselines` added `evaluate_baselines.ts` ([research program](research-program.md), "Evaluation harness").

- **Built in Blueprint (step 3).** The harness decides whether a model may be promoted over the deterministic evaluator. That makes it part of a trustworthy validation baseline, which step 3 names as a hard part to build in-house. Step 3 answers before step 5, so its metrics, sign test, lexical retrieval, and reference candidate are Blueprint's own code over bun's built-in `node:crypto`. The `yaml` package stays the one dependency.
- **No model imported.** The harness runs no language model, embedding model, or decision checkpoint. Hosted inference is "Not yet settled" under buy versus build. The governed embedding model (`models/embedding.lock`) runs in nexum, which Blueprint's tooling does not link. A generator is an external command named at run time (`--generator`), so the harness depends on no model vendor. Without one, the generative row is `unsupported`.

## Engine server and client adapters: built, nothing imported, 29 October 2026

`platform-blueprint-engine-baseline` added the engine under `engine/` ([research program](research-program.md), "Engine baseline", and [client compatibility](client-compatibility.md)).

- **Built (steps 2 and 4).** The adapters carry authentication, refusal of fields that change a request's meaning, and the engine's usage and provenance, which is the trust layer step 2 says to build. LLM gateways such as LiteLLM run as their own system with their own keys, store, and routing, and change on a vendor's strategy, so step 4 refuses them. The server is bun's built-in `Bun.serve` and `fetch`, the serializers are Blueprint's own code, and the `yaml` package stays the one dependency.
- **The upstream model is configuration.** The engine reaches its pinned model through its own thin OpenAI-compatible client, with no vendor SDK, the same way Platform reaches Dave's rented model (section 3 of the root's `docs/engineering-strategy.md`, "Not yet settled": the first Dave's rented model is decided, and which providers inference routes to is open). The engine names no provider. It calls only a loopback upstream or one in the manifest's `approved_upstreams`, which is empty, because grounding sends rule text and rule text is never disclosed ([client compatibility](client-compatibility.md#running-the-engine)). Its tests use a scripted fake upstream (`tests/fixtures/fake-upstream.ts`), which is not a language model.
- **Not imported: the vendors' SDKs.** The Anthropic and OpenAI SDKs would add a client the engine does not need. The engine is the server side of both protocols, and both serializers are small enough to read in one file each.

## Rule text a caller may learn, 14 November 2026

A caller of the engine learns rule IDs only, never rule text. This follows from the existing rule that Blueprint rule text is never disclosed (`blueprint/LICENSE` line 6, [scope](scope.md) line 5). It is a deduction from that rule, so no new owner decision is recorded.

- Grounding still sends full rule text to the upstream, because the model needs it to answer. That is allowed only on loopback or an approved upstream, as before.
- The engine filters the reply. `withholdRuleText` in `engine/core.ts` replaces any run of 8 or more consecutive words, compared without case or punctuation, that a retrieved rule contains with `[rule text withheld]`. `Engine.answer` applies it to every text block, so `/v1/chat/completions`, `/v1/messages`, and streamed replies all pass through it. Rule IDs, and quotes shorter than 8 words, pass.
- The filter bounds verbatim disclosure only. A model asked to paraphrase a rule is not stopped, so a remote upstream still needs an owner decision under a no-disclosure agreement.
- Tests: `tests/engine.test.ts` ("a caller learns rule IDs only, never rule text"). Review finding SUITE-7.

## The engine fails closed, 14 November 2026

The engine refuses to start with zero rule records (`no_rule_records`, from `releaseIndex` in `engine/core.ts`) and without `BLUEPRINT_ENGINE_INDEX_SHA256` (`index_not_pinned`, from `engine/serve.ts`). `serve.ts` exits 2 in both cases. `evaluate_rules.ts` exits 2 on a snapshot with no rules, because nothing was evaluated, which Platform reads as `evaluator_failed`. Review finding SUITE-8.

## The Anthropic Messages adapter is kept, 14 November 2026

`engine/anthropic.ts` (the `/v1/messages` route) is kept. Its named consumer is Claude Code, the coding agent the conformance gate runs through `ANTHROPIC_BASE_URL`: `evaluate_baselines.ts` requires the `claude-code` workflows in `evaluation/client-conformance.json` (`agentGate`). If the owner drops Claude Code as a supported client, delete the adapter, the route, its tests, and the `claude-code` evidence together. No other consumer exists today.
