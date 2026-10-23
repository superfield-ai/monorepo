# Agent client compatibility contract

Status: **design target, not verified support**. The runtime and model backend do not exist in this repository yet. This contract records the first two clients and the tests required before claiming compatibility. It is based on the [OpenCode custom provider documentation](https://opencode.ai/docs/providers/), [Claude Code gateway protocol](https://code.claude.com/docs/en/llm-gateway-protocol), [Claude Code gateway setup](https://code.claude.com/docs/en/llm-gateway-connect), and [Claude Code model configuration](https://code.claude.com/docs/en/model-config). Recheck those contracts when testing newer CLI versions.

## Target protocols

| Client | Connection | Required request path | Response format | Model selection |
| --- | --- | --- | --- | --- |
| OpenCode | Custom provider using `@ai-sdk/openai-compatible` and `baseURL` ending in `/v1` | `POST /v1/chat/completions` | OpenAI Chat Completions JSON and `data:` SSE chunks | Explicit configured model ID; expose `GET /v1/models` for discovery and direct API clients. |
| Claude Code | `ANTHROPIC_BASE_URL` pointing at the service root | `POST /v1/messages`, including requests with `?beta=true` | Anthropic Messages JSON and typed SSE events | `ANTHROPIC_CUSTOM_MODEL_OPTION` or gateway model discovery through `/v1/models`. |

Claude Code's `/v1/messages/count_tokens` is optional according to its gateway guide; without it, the client estimates context use. Its best-effort `HEAD /api/hello` startup probe may be answered or rejected. OpenCode can use `@ai-sdk/openai` for a Responses API provider, but that is outside the first target. An OpenAI Chat endpoint alone cannot serve Claude Code through `ANTHROPIC_BASE_URL`.

## One core, two adapters

The internal agent request should preserve ordered conversation turns, role, text and structured content blocks, tool definitions, tool results, model ID, output limit, and cancellation signal. The response should preserve text blocks, tool invocations with stable IDs and JSON arguments, finish reason, measured token usage, and pinned corpus/model versions. An adapter may reject a feature only with a protocol-correct error; it must never silently drop a tool, image, thinking, or schema field that changes the request's meaning. The core should retrieve rule IDs and evidence, then use a generative model for prose and tool calls. The bounded decision model remains a separate typed component.

The OpenAI adapter maps `messages`, `tools`, `tool_choice`, and `tool` role results to the core. It returns `choices[].message` or streaming `choices[].delta`, `tool_calls` with IDs, finish reasons, and measured usage. The Anthropic adapter maps top-level `system`, `messages[].content` blocks, `tools`, and `tool_choice`; it returns `text` or `tool_use` blocks, `stop_reason`, and `usage`. For tool results, the next Anthropic request contains `tool_result` blocks matching prior `tool_use` IDs. Anthropic streaming must emit ordered `message_start`, content block events, `message_delta`, and `message_stop`, following the [Messages streaming contract](https://platform.claude.com/docs/en/build-with-claude/streaming). These are separate serializers; emitting OpenAI chunks on `/v1/messages` would fail the client.

Authentication should accept a configured bearer token for OpenCode. Claude Code supports `ANTHROPIC_AUTH_TOKEN` as `Authorization: Bearer` or `ANTHROPIC_API_KEY` as `x-api-key`; choose and test at least one, and document the accepted form. Handle `anthropic-version` and `anthropic-beta` explicitly. Unknown beta features need a clear supported response or protocol-correct error. Preserve `?beta=true` routing. Do not advertise extended thinking, image input, prompt caching, or JSON schema controls until the backend and adapters have implemented and tested them.

## Proposed local configuration

The model ID and port below are placeholders for a future pinned deployment. The examples are configuration targets, not runnable instructions today.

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
claude --model blueprint-agent-v0
```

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

As of 2026-09-30, local binaries are available: OpenCode `1.18.33` and Claude Code `2.1.285`. Their documented protocol targets have been reviewed; no Blueprint runtime is running, so no conformance row has passed. The next implementation milestone is a callable LLM baseline behind the shared core, followed by adapters and these client runs.
