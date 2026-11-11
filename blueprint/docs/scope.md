# Scope

## Purpose

Blueprint owns the knowledge, model, and runtime work that turns Superfield's software engineering blueprints into usable AI capabilities. The current YAML rule catalog and examples provide the starting content. That content is training data for Superfield's fine-tuned model, so it is never disclosed, published, or released. The work here includes preparing it for training, building and evaluating an LLM track and a decision model track, and serving the resulting agent to external harnesses and CLIs.

## Two model tracks

| Track | Intended use | Expected output |
| --- | --- | --- |
| LLM | Interpret a project situation, explain applicable blueprint guidance, and propose actions grounded in the rules. | Natural language and, where useful, structured artifacts with rule references. |
| Decision model | Answer a bounded question about a supplied situation, such as which rule applies, whether a proposed action violates a constraint, or whether review is required. | A validated choice or score from a defined schema, with uncertainty information where the model supports it. |

The decision model direction is inspired by [Jev AI's description of typed decisions](https://github.com/jev-ai). It does not establish a model architecture, vendor, serving API, or performance claim for this project.

## Responsibilities

- Maintain the canonical blueprint rules, their identifiers and relationships, and the examples that explain them.
- Define versioned dataset formats and transformations from source rules into training and evaluation examples. Keep source references so each example can be traced back to the rule and source revision that produced it.
- Curate labeled scenarios, including applicable and inapplicable rules, conflicting constraints, and cases that should defer to a human. Record review status and resolve ambiguous labels.
- Keep training, validation, and held out evaluation data separate. Check for duplicates and leakage across splits, especially examples derived from the same rule or scenario.
- Develop, compare, and evaluate candidate LLM and decision models against reproducible baselines. Record data versions, model versions, metrics, and observed failures.
- Define output contracts and evaluation criteria for consumers before integrating either model into product workflows.
<!-- SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) DOC: decision pending: drop the Anthropic Messages adapter here, and Claude Code in the paragraphs below, if decisions.md names no consumer for anthropic.ts. -->
- Build and operate a versioned agent runtime that accepts prompts, retrieves applicable rules, invokes the appropriate model components, and returns grounded answers through OpenAI-compatible and Anthropic Messages HTTP adapters.

## Agent runtime and API

The runtime is the integration boundary for OpenCode and Claude Code. A shared agent core should accept normalized conversation turns, retrieve rules, and call the appropriate model components. Protocol adapters should preserve each client's message roles, content blocks, tool turns, streaming events, usage fields, authentication, errors, and cancellation behavior. The service should expose a stable, versioned model ID and record model, dataset, and rule-corpus versions in traces.

For OpenCode, start with a documented subset of OpenAI-style `POST /v1/chat/completions` and `GET /v1/models`. Its [custom provider guide](https://opencode.ai/docs/providers/) maps `@ai-sdk/openai-compatible` to Chat Completions. For Claude Code, implement Anthropic-style `POST /v1/messages`, including its content-block and streaming contract; token counting is optional in its [gateway protocol guide](https://code.claude.com/docs/en/llm-gateway-protocol). Add OpenAI `POST /v1/responses` only when a target client needs it. These are distinct wire protocols and require separate conformance tests. See [Client compatibility](client-compatibility.md).

The prompt endpoint serves the **agent or LLM path**. The decision model's typed choice, score, and probability outputs also need a first-class internal contract and may receive a separate public endpoint when a consumer needs them. A decision-only model cannot fulfill arbitrary text-generation prompts by itself.

## Current state

`blueprint/` contains blueprint and implementation rules in `rules/`, a relationship graph, development documents, examples, validation scripts, and a graph viewer. These are source materials and authoring tools. There is no declared training dataset, benchmark, training pipeline, trained model, or agent-serving runtime in Blueprint yet.

## Boundaries and open decisions

Product applications may consume the runtime, but their workflow integrations and user interfaces belong with those applications. Dataset licensing and permissions, target model families, training method, deployment environment, latency and cost targets, decision confidence policy, and the exact protocol features accepted by each target client need explicit choices and tests before support is claimed.
