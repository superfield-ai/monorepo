# Plan

This is the working plan for expanding Blueprint from a rule catalog into a source, development, and serving repository for LLM and decision model work. Phases describe outcomes, not a claim that the model design has already been chosen.

## 1. Inventory and contracts

- Inventory rule files, examples, identifiers, relationships, and existing validation gaps.
- Define initial LLM tasks and bounded decision tasks from real Superfield use cases. Specify inputs, allowed outputs, abstention or review outcomes, and how each result will be checked.
- Inventory the harnesses and CLIs that should call the agent. Record which OpenAI-compatible endpoints and features each actually uses, including streaming, tool calls, and conversation handling.
- Record data rights and usage constraints for every source; decide whether any outside content can enter the training set.
- Agree on initial success measures, including correctness, rule grounding, calibration for decision outputs, latency, and cost where relevant.

**Done when:** task definitions, source and client inventory, data usage policy, and baseline evaluation criteria are versioned in the repository.

## 2. Build versioned datasets

- Define schemas for source records, scenarios, labels, provenance, and dataset manifests.
- Transform the rule catalog and reviewed examples into candidate training records while preserving rule IDs and source revisions.
- Add reviewed positive, negative, conflicting, and uncertain scenarios for both tracks.
- Create train, validation, and held out splits; check duplicates, leakage, ambiguous labels, and format validity.

**Done when:** a reproducible command produces a versioned dataset with a manifest, provenance, split assignments, and validation results.

## 3. Establish baselines

- Create an evaluation set that reflects actual blueprint decisions and contains failure cases.
- Measure a simple retrieval or prompt based LLM baseline and a simple bounded decision baseline before training specialized models.
- Review errors by rule domain and scenario type; revise labels or task contracts where the benchmark exposes ambiguity.

**Done when:** baseline results and error analysis can be reproduced from pinned data and model or tool versions.

## 4. Develop both model tracks

- LLM: experiment with an appropriate training or adaptation method, then evaluate rule grounding, instruction following, and answer quality against the baseline.
- Decision model: experiment with a model suited to the defined answer schemas, then evaluate accuracy, calibration, abstention or review behavior, and runtime characteristics against the baseline.
- Keep training configurations, checkpoints or artifact references, and evaluation reports tied to dataset versions. Promote a candidate only when it passes the agreed criteria.

**Done when:** each track has a reproducible candidate evaluation and a documented decision to promote, revise, or stop.

## 5. Build the agent runtime

- Define a stable internal request contract separating prompt handling, rule retrieval, LLM generation, typed decisions, and exact policy checks. Pin the rule corpus, dataset, and model versions used for each response.
- Serve a tested OpenAI-compatible subset of `/v1/chat/completions` and `/v1/models` for message-based clients. Support non-streaming and streaming text responses, model selection, usage fields, authentication, and clear errors for unsupported request fields.
- Add `/v1/responses` for harnesses that require its item, state, or tool-call behavior. Implement and test its response and streaming shapes independently from Chat Completions.
- Define the decision model's typed internal contract and a separate endpoint only when a direct decision consumer requires it. Keep decisions and rule citations visible in runtime traces.
- Test real requests from at least two target harnesses or CLIs, including a multi-turn prompt and any tool-call workflow those clients require. Measure cold start, p95 latency, throughput, memory, and failure recovery.

**Done when:** a target client can point its API base URL at the runtime, select a pinned Blueprint model, complete its documented prompt workflow, and receive a valid response without client-specific patches.

## 6. Prepare for use

- Publish versioned input and output contracts and model cards that state intended uses and known limits.
- Validate each candidate on held out scenarios and representative consumer workflows.
- Define monitoring and feedback paths for incorrect answers, distribution changes, and later retraining.
- Publish an API capability matrix, deployment instructions, and a smoke test that exercises the runtime through a standard client.

**Done when:** a consumer can integrate a pinned model version through the runtime and verify its outputs against the published contract.

## Immediate next work

The [source inventory](source-inventory.md) and [draft task contracts](task-contracts.md) now define the initial corpus and labeling targets. Next, review source rights, label a representative pilot set, choose two target harnesses or CLIs, and set numerical acceptance thresholds from that evidence. Model architecture and training infrastructure follow from those decisions.
