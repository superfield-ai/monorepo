# Scope

## Purpose

This repository owns the knowledge, model, and runtime work that turns Superfield's software engineering blueprints into usable AI capabilities. The current YAML rule catalog and examples provide the starting content. The work here includes preparing that content as training data, building and evaluating an LLM track and a decision model track, and serving the resulting agent to external harnesses and CLIs.

## Two model tracks

| Track | Intended use | Expected output |
| --- | --- | --- |
| LLM | Interpret a project situation, explain applicable blueprint guidance, and propose actions grounded in the rules. | Natural language and, where useful, structured artifacts with rule references. |
| Decision model | Answer a bounded question about a supplied situation, such as which rule applies, whether a proposed action violates a constraint, or whether review is required. | A validated choice or score from a defined schema, with uncertainty information where the model supports it. |

The decision model direction is inspired by [Jev AI's description of typed decisions](https://github.com/jev-ai). It does not establish a model architecture, vendor, serving API, or performance claim for this project.

## Repository responsibilities

- Maintain the canonical blueprint rules, their identifiers and relationships, and the examples that explain them.
- Define versioned dataset formats and transformations from source rules into training and evaluation examples. Keep source references so each example can be traced back to the rule and source revision that produced it.
- Curate labeled scenarios, including applicable and inapplicable rules, conflicting constraints, and cases that should defer to a human. Record review status and resolve ambiguous labels.
- Keep training, validation, and held out evaluation data separate. Check for duplicates and leakage across splits, especially examples derived from the same rule or scenario.
- Develop, compare, and evaluate candidate LLM and decision models against reproducible baselines. Record data versions, model versions, metrics, and observed failures.
- Define output contracts and evaluation criteria for consumers before integrating either model into product workflows.
- Build and operate a versioned agent runtime that accepts prompts, retrieves applicable rules, invokes the appropriate model components, and returns grounded answers through an OpenAI-compatible HTTP API.

## Agent runtime and API

The runtime is the integration boundary for harnesses and CLIs. It should expose a stable model name, accept system/developer/user messages and conversation history, and return text answers that cite rule IDs. It should also support streaming, usage reporting, authentication, request tracing, model and dataset version reporting, and explicit errors for unsupported features. Tool calls need an end-to-end compatibility test with the target harness before being advertised.

Start with a documented subset of `/v1/chat/completions` and `/v1/models` for clients that use message-based prompts. Add `/v1/responses` for clients that require its item and tool-call semantics. The two APIs have different request, response, and streaming shapes, so compatibility must be tested per endpoint rather than claimed for the whole OpenAI API. [Official OpenAI documentation](https://developers.openai.com/api/docs/guides/migrate-to-responses) recommends Responses for new integrations while confirming that Chat Completions remains supported.

The prompt endpoint serves the **agent or LLM path**. The decision model's typed choice, score, and probability outputs also need a first-class internal contract and may receive a separate public endpoint when a consumer needs them. A decision-only model cannot fulfill arbitrary text-generation prompts by itself.

## Current state

The repository contains blueprint and implementation rules in `rules/`, a relationship graph, development documents, examples, validation scripts, and a graph viewer. These are source materials and authoring tools. There is no declared training dataset, benchmark, training pipeline, trained model, or agent-serving runtime in the repository yet.

## Boundaries and open decisions

Product applications may consume the runtime, but their workflow integrations and user interfaces belong with those applications. Dataset licensing and permissions, target model families, training method, deployment environment, latency and cost targets, decision confidence policy, and the exact API features required by target harnesses need explicit choices before implementation. The plan begins with those choices and measurable baselines rather than assuming them here.
