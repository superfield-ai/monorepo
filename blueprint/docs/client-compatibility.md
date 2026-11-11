# Agent client compatibility contract

Status: **served, with protocol evidence on a scripted upstream**, 29 October 2026 (`platform-blueprint-engine-baseline`). The engine is `engine/serve.ts`, with one adapter per protocol (`engine/openai.ts`, `engine/anthropic.ts`) over one core (`engine/core.ts`). Unmodified OpenCode and Claude Code CLIs completed every conformance workflow below against it ([Current evidence](#current-evidence)). The upstream in that run is a scripted fake, not a language model, so this proves protocol compatibility, not agent usefulness. This contract is based on the [OpenCode custom provider documentation](https://opencode.ai/docs/providers/), [Claude Code gateway protocol](https://code.claude.com/docs/en/llm-gateway-protocol), [Claude Code gateway setup](https://code.claude.com/docs/en/llm-gateway-connect), and [Claude Code model configuration](https://code.claude.com/docs/en/model-config). Recheck those contracts when testing newer CLI versions.

## Target protocols

<!-- SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) REMOVE: decision pending: if blueprint/docs/decisions.md names no consumer for engine/anthropic.ts, drop the Claude Code row below, the Anthropic Messages column of the capability matrix, and the Claude Code configuration section. -->

| Client | Connection | Required request path | Response format | Model selection |
| --- | --- | --- | --- | --- |
| OpenCode | Custom provider using `@ai-sdk/openai-compatible` and `baseURL` ending in `/v1` | `POST /v1/chat/completions` | OpenAI Chat Completions JSON and `data:` SSE chunks | Explicit configured model ID; expose `GET /v1/models` for discovery and direct API clients. |
| Claude Code | `ANTHROPIC_BASE_URL` pointing at the service root | `POST /v1/messages`, including requests with `?beta=true` | Anthropic Messages JSON and typed SSE events | `ANTHROPIC_CUSTOM_MODEL_OPTION` or gateway model discovery through `/v1/models`. |

Claude Code's `/v1/messages/count_tokens` is optional according to its gateway guide; without it, the client estimates context use. Its best-effort `HEAD /api/hello` startup probe may be answered or rejected. OpenCode can use `@ai-sdk/openai` for a Responses API provider, but that is outside the first target. An OpenAI Chat endpoint alone cannot serve Claude Code through `ANTHROPIC_BASE_URL`.

## One core, two adapters

The internal agent request should preserve ordered conversation turns, role, text and structured content blocks, tool definitions, tool results, model ID, output limit, and cancellation signal. The response should preserve text blocks, tool invocations with stable IDs and JSON arguments, finish reason, measured token usage, and pinned corpus/model versions. An adapter may reject a feature only with a protocol-correct error; it must never silently drop a tool, image, thinking, or schema field that changes the request's meaning. The core should retrieve rule IDs and evidence, then use a generative model for prose and tool calls. The bounded decision model remains a separate typed component.

The OpenAI adapter maps `messages`, `tools`, `tool_choice`, and `tool` role results to the core. It returns `choices[].message` or streaming `choices[].delta`, `tool_calls` with IDs, finish reasons, and measured usage. The Anthropic adapter maps top-level `system`, `messages[].content` blocks, `tools`, and `tool_choice`; it returns `text` or `tool_use` blocks, `stop_reason`, and `usage`. For tool results, the next Anthropic request contains `tool_result` blocks matching prior `tool_use` IDs. Anthropic streaming must emit ordered `message_start`, content block events, `message_delta`, and `message_stop`, following the [Messages streaming contract](https://platform.claude.com/docs/en/build-with-claude/streaming). These are separate serializers; emitting OpenAI chunks on `/v1/messages` would fail the client.

Authentication should accept a configured bearer token for OpenCode. Claude Code supports `ANTHROPIC_AUTH_TOKEN` as `Authorization: Bearer` or `ANTHROPIC_API_KEY` as `x-api-key`; choose and test at least one, and document the accepted form. Handle `anthropic-version` and `anthropic-beta` explicitly. Unknown beta features need a clear supported response or protocol-correct error. Preserve `?beta=true` routing. Do not advertise extended thinking, image input, prompt caching, or JSON schema controls until the backend and adapters have implemented and tested them.

## Running the engine

```sh
bun engine/serve.ts   # BLUEPRINT_ENGINE_API_KEY_FILE, _UPSTREAM_URL, _UPSTREAM_MODEL; see the file's header
```

<!-- SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) DOC: the next sentence must say `BLUEPRINT_ENGINE_INDEX_SHA256` is required and that the engine refuses to start on an index with zero rule records. -->

The engine refuses to start without a client key file (mode 0600), an upstream URL and model, and a valid manifest (`engine/engine.json`). A remote upstream must be approved (below), and then needs https and a key file. `BLUEPRINT_ENGINE_INDEX_SHA256` pins the rule index. Every answer names the index digest and the upstream model in `blueprint-*` response headers, and OpenAI answers carry it in `system_fingerprint`.

<!-- SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) DOC: decision pending: reword this paragraph to match the decided disclosure policy (IDs only means grounding carries no full rule text, or the reply is filtered). -->
**Rule: rule text stays on approved upstreams.** Grounding puts the retrieved rules' text in the upstream prompt, and Blueprint rule text is never disclosed: `blueprint/LICENSE` line 6, the root's `LICENSE.md` line 18, "Licensing" in the root's `docs/engineering-strategy.md` (line 87), and [scope](scope.md) line 5. So the engine calls an upstream only on loopback (plain http on `127.0.0.1`, `localhost`, or `[::1]`) or one listed in `approved_upstreams` in `engine/engine.json`. Any other upstream refuses to start, by name: `engine/serve.ts` exits 2 with `upstream_not_approved`, and `engine/decide.ts` refuses the same upstream. The list ships empty and stays empty until an owner decision approves a provider under a no-disclosure agreement and is recorded here and in [decisions](decisions.md). `tests/engine.test.ts` ("rule text stays on approved upstreams") proves both sides. A loopback upstream is also never reached through a proxy: bun's fetch sends even `127.0.0.1` through `HTTP_PROXY` unless `NO_PROXY` names it, and a CI lane sets the proxy with an empty `NO_PROXY` (`ctl/crates/flowd/src/server.rs`, `apply_granted_capabilities`). `engine/upstream.ts` adds the loopback hosts to `NO_PROXY` and `no_proxy` at load and before every loopback call. `tests/engine.test.ts` ("a proxy in the environment never sees loopback traffic") runs the engine and `engine/decide.ts` under that environment and asserts the proxy saw nothing.

## Capability matrix

What each adapter accepts, ignores, and refuses, as served on 29 October 2026. A refusal is a 400 in the protocol's own error shape and names the field. Nothing that changes a request's meaning is dropped.

| | OpenAI Chat (`/v1/chat/completions`) | Anthropic Messages (`/v1/messages`) |
| --- | --- | --- |
| Turns | `system`/`developer` (first ones become system, later ones stay in place), `user`, `assistant` with `tool_calls`, `tool` | `system` (string or text blocks), `user`, `assistant`, and `system` turns inside `messages` (Claude Code sends them) |
| Content | text parts | `text`, `tool_use`, `tool_result` (string or text blocks, `is_error`) |
| Tools | `function` tools, `tool_choice` `auto`/`none`/`required`/named, `parallel_tool_calls` | client tools with `input_schema`, `tool_choice` `auto`/`any`/`none`/`tool`, `disable_parallel_tool_use` |
| Streaming | `stream`, `stream_options.include_usage`; chunks then `[DONE]` | `stream`; `message_start`, block start/delta/stop, `message_delta`, `message_stop` |
| Passed to the upstream | `max_tokens`/`max_completion_tokens`, `temperature`, `top_p`, `stop`, `seed` | `max_tokens`, `temperature`, `top_p`, `stop_sequences` |
| Accepted, not forwarded (no change of meaning) | `user` | `metadata`, `top_k`, `cache_control` (no prompt caching is offered), `thinking` `disabled`/`adaptive` (the model never thinks), `context_management` edits of type `clear_thinking_*` (there is no thinking to clear), `output_config.effort` |
| Refused | any other top-level field (`response_format`, `n`, `logprobs`, `functions`, ...), image or audio parts, `strict` tools, non-function tools | any other top-level field, `image`/`document`/`thinking` blocks, `thinking` `enabled`, server tools (`web_search_...`), tool fields such as `defer_loading`, other `context_management` edits, `output_config.format`, an assistant prefill as the last turn |
| Headers | `Authorization: Bearer` | `x-api-key` or `Authorization: Bearer`; `anthropic-version` absent or `2023-06-01`; `anthropic-beta` from the list in `engine/anthropic.ts`, any other refused by name; `?beta=true` |

Both adapters refuse, before any upstream call, a tool result that answers no tool call in the turn before it and a tool call left without a result in the next turn. That is the check that catches an adapter that drops a tool turn. Status codes: 401 for a missing or wrong key, 404 for an unknown model or path, 400 for a malformed or refused request or one over `BLUEPRINT_ENGINE_CONTEXT_TOKENS` (`context_length_exceeded`), 413 for a body over `BLUEPRINT_ENGINE_MAX_BODY_BYTES`, 502 for an upstream failure (including an answer without token usage or with tool arguments that are not a JSON object), 504 for an upstream slower than `BLUEPRINT_ENGINE_TIMEOUT_SECS`. A client that disconnects aborts the upstream call. `/v1/messages/count_tokens` answers 404, so Claude Code estimates context itself.

Claude Code 2.1.312 first sends the `advanced-tool-use-2025-11-20` beta, which the engine refuses because it serves no tool search. Claude Code then retries without it and succeeds. Its other betas are accepted because they change nothing the engine serves or gate a field the engine refuses on its own.

## Local configuration

The examples below match the conformance run. The port is a placeholder.

OpenCode `opencode.json`:

```json
{
  "$schema": "https://opencode.ai/config.json",
  "provider": {
    "blueprint": {
      "npm": "@ai-sdk/openai-compatible",
      "name": "Blueprint",
      "options": {
        "baseURL": "http://127.0.0.1:8000/v1",
        "apiKey": "{env:BLUEPRINT_API_KEY}"
      },
      "models": {
        "blueprint-agent-v0": { "name": "Blueprint agent v0" }
      }
    }
  },
  "model": "blueprint/blueprint-agent-v0"
}
```

Claude Code shell configuration:

```sh
export ANTHROPIC_BASE_URL=http://127.0.0.1:8000
export ANTHROPIC_AUTH_TOKEN="$BLUEPRINT_API_KEY"
export ANTHROPIC_CUSTOM_MODEL_OPTION=blueprint-agent-v0
export ANTHROPIC_DEFAULT_HAIKU_MODEL=blueprint-agent-v0
claude --model blueprint-agent-v0
```

`ANTHROPIC_DEFAULT_HAIKU_MODEL` sends Claude Code's background calls to the engine too. Claude Code 2.1.312 warns that it does not recognize the model and assumes a 200k context window. OpenCode needs `OPENCODE_DISABLE_MODELS_FETCH=1` on a host without egress, or it waits for its model catalogue and never sends a request.

The Anthropic base URL has no `/v1` suffix because Claude Code appends `/v1/messages`. The custom model option avoids relying on built-in Anthropic model IDs. A deployment may instead implement Claude Code's optional gateway model discovery; verify that behavior with the tested CLI version.

## Conformance gate

| Workflow | OpenCode | Claude Code | Pass evidence |
| --- | --- | --- | --- |
| Startup and model selection | Configured model appears and can be selected. | Custom model is selected; startup probe does not block. | Record CLI version, request path, model ID, and first response. |
| Single and multi-turn text | Send system/user/assistant turns. | Send system and user/assistant Messages content. | Correct answer, role order, rule citation, and usage. |
| Streaming and cancellation | Parse Chat SSE chunks, final chunk, and `[DONE]`. | Parse ordered Anthropic SSE events through message completion. | No parser errors; stop on cancellation. |
| Tool round trip | Receive a `tool_calls` finish, execute one safe read tool, send its result, and continue. | Receive a `tool_use` block, execute the same tool, send `tool_result`, and continue. | Stable call ID, valid JSON arguments, final grounded response. |
| Errors and limits | Invalid model, auth failure, malformed request, unsupported field, context limit. | Same, including unsupported beta feature and `?beta=true`. | Protocol-correct status and error body; no silent feature loss. |
| Recovery | Restart server during or between requests. | Same. | Client reports failure clearly and a new request succeeds. |

Run these flows with unmodified installed CLIs and a pinned server build. Record the exact versions, commands, request traces with secrets redacted, outcomes, and unsupported fields. A direct `curl` response or a unit test alone does not establish client compatibility. Measure p50/p95 latency and memory only after both protocol workflows are valid.

## Current evidence

`bun engine/client_conformance.ts --out FILE` runs the conformance gate with the installed CLIs, a real engine process, and the scripted fake upstream, and writes evidence the harness reads with `--agent-evidence` ([research program](research-program.md), "Engine baseline"). Each workflow is judged from the CLI's own output and exit status and from the engine's redacted request trace (`BLUEPRINT_ENGINE_TRACE_FILE`: headers without credentials, field shapes, never text). The run on 2 November 2026, after the upstream request began refusing redirects (`blueprint-engine-refuses-upstream-redirects`), is recorded in `evaluation/client-conformance.json`, with the commit it ran on (b9c5ca21).

| Workflow | OpenCode 1.19.4 | Claude Code 2.1.312 |
| --- | --- | --- |
| Startup and model selection | pass | pass, after one refused beta it drops |
| Single-turn text with a rule citation | pass | pass |
| Multi-turn (`--continue`) | pass | pass |
| Streaming | pass | pass |
| Cancellation (SIGINT while the upstream holds) | pass: the upstream call is aborted | pass: the upstream call is aborted |
| Tool round trip (the client's own read tool) | pass | pass |
| Errors: wrong key, unknown model | pass: 401 and 404 reported, client exits | pass: 401 and 404 reported, client exits |
| Recovery: engine down, then restarted | pass: refused connection reported, then success | pass: refused connection reported, then success |

What this does not show: any model's answer quality, latency under a real model, or context-limit behaviour with a real model's window. The evidence names the scripted upstream as its model, so the harness's agent gate stays `unsupported` for every model it judges. Claude Code ran with `CLAUDE_CODE_MAX_RETRIES=2`: with its default it retries a 401 or a refused connection for minutes before it reports. Both CLIs ran in scratch homes, never the user's configuration. The Platform side is `platform/tests/dave.rs`, which runs Dave through the engine ([onboarding](../../platform/docs/onboarding.md), section 3).
