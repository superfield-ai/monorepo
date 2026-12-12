# Research program: Blueprint models

## Goal and assumptions

Turn the rule catalog into two useful capabilities: a tool-capable LLM that explains and applies blueprint guidance, and a decision model that answers bounded questions with typed outputs. The ranking below is a **research priority**, based on the current repository and expected engineering effort; it is not a measured result. Re-rank after the first held out evaluation and a client-facing agent baseline.

Blueprint currently has YAML rules with stable numbers, hashes, descriptions, and links; a generated relationship graph; and examples. It has no labeled scenario dataset, benchmark, training pipeline, or trained model. The source corpus is relatively small for training a general model from scratch. The main uncertainty is whether representative decision scenarios can be labeled consistently enough to train and evaluate a useful model.

For this program, “like Jev” means **state plus a typed question yields a bounded, software-readable answer**, possibly with probabilities. It does not imply that Jev's weights, training method, or API are available or should be copied. TypeSafe's [Jev introduction](https://docs.typesafe.ai/introduction) describes Choice, Score, and yes/no question types; this program starts with a narrower contract chosen from actual Blueprint use cases.

The central technical hypothesis is to reuse pretrained language-model weights as semantic feature extractors and train smaller decision heads that score natural-language questions and answer options without generating a response token by token. This is analogous to adapting a pretrained vision encoder with a task head. The question and option text must be inputs at inference time; a fixed classifier over today's rule IDs would not test the desired ability to handle new decision questions. Published projects show that this architecture is implementable, but their accuracy, calibration, coding-agent usefulness, and transfer to Blueprint remain untested. The decision model cannot replace the generative model needed by OpenCode or Claude Code; that requirement must be tested independently.

## Ranked approaches

| Rank | Architecture | Why it ranks here | Main limitation | Advance when |
| --- | --- | --- | --- | --- |
| **1** | **Retrieval grounded LLM plus a pretrained encoder with dynamic decision heads** | Could serve both outputs. A pretrained encoder supplies semantics; heads score runtime question and option text without decoding an answer. Rules remain available for provenance and updates. | Requires head training, diverse labels, and two inference paths. It is not justified until it beats simpler baselines on Blueprint data and risk thresholds. | Advance only if it improves the controlled decision benchmark while preserving the LLM agent's client workflow and operating budget. |
| **2** | **Retrieval grounded LLM plus adaptation of an existing open decision checkpoint** | Reuses a working decision head and serving path, reducing implementation time. | Checkpoints may have domain, context, option-count, or calibration limits. | Test available checkpoints before building a new head; keep one if it meets the task contract. |
| **3** | **Retrieval grounded LLM plus direct option-logit scoring from a frozen model** | Gives typed probabilities without head training or response decoding and establishes a strong reuse baseline. | Option wording and tokenization can change scores; a larger decoder may still be costly. | Benchmark alongside rank 1 as soon as the first labeled set exists. |
| **4** | **One retrieval grounded LLM for explanations and generated typed decisions** | Fastest end-to-end prototype and useful comparison for decision quality. | Schema validity does not imply correct or calibrated decisions; answer decoding adds latency. | Keep if measured quality, latency, and cost satisfy the contract. |
| **5** | **Rank 1 or 2 plus parameter efficient LLM tuning** | Can teach the explanation model Blueprint's output format and application style. | Narrow examples may teach surface patterns without improving real decisions. | Try after a recurring explanation failure is measured. |
| **6** | **Pretrain new foundation models from scratch** | Maximum architectural control. | The present corpus and labels do not justify the data and compute cost. | Reconsider only after the other approaches have measured limits and much more diverse data exists. |

### 1. Pretrained encoder with dynamic decision heads

**Shape:** parse the YAML into versioned rule records; index rule text and graph neighbors; retrieve candidate rules for a scenario; give them to an LLM for an explanation with cited rule IDs. For a decision, encode the supplied state, question, and option descriptions with a pretrained bidirectional model, then score each option with a trainable head. The answer set is declared at request time. A yes/no question is a two-option case; ordered scores need an explicit ordinal treatment. Validate the selected option in code, calibrate probabilities on separate data, and route uncertain cases to review.

[ModernBERT-large](https://huggingface.co/answerdotai/ModernBERT-large) is a candidate encoder, not an already trained Blueprint decision model. [Laya](https://huggingface.co/convaiinnovations/laya) demonstrates a ModernBERT backbone with a decision head that scores runtime options. [NanoJev](https://github.com/TianyuCodings/NanoJev) demonstrates a different backbone, Qwen3-0.6B, with decision heads and parallel questions. Their author-reported results are evidence of implementation feasibility, not a performance estimate for Blueprint.

Start retrieval with a lexical index and add dense retrieval or reranking if recall on paraphrased scenarios is poor. Cross-encoder passage reranking is an established candidate ([Nogueira and Cho](https://arxiv.org/abs/1901.04085)); retrieval augmented generation motivates grounding explanations in current rule text ([Lewis et al.](https://arxiv.org/abs/2005.11401)).

**First experiment:** compare lexical and dense top-k rule recall; then run the same LLM workflow with no rules, retrieved rules, and reviewer-selected rules. This separates retrieval failure from judgment failure. For decisions, establish an exact-rule or lexical baseline first, then compare a frozen encoder head, direct logit scoring, and a generated decision before tuning the backbone. Test unseen question wording and option sets, not just held out scenarios under familiar labels. State whether held-out rule families are available to retrieval; in-domain and transfer results must not be conflated.

### 2. Adapt an existing decision checkpoint

Evaluate [Laya's released checkpoints](https://huggingface.co/convaiinnovations/laya) on Blueprint questions without tuning, then fine-tune a permitted checkpoint on reviewed examples if it is viable. Laya's own model card reports that its base checkpoints perform poorly on one typed-decisions benchmark before domain tuning; this is a reason to measure adaptation rather than assume strong zero-shot performance. [GLiNER2](https://github.com/fastino-ai/GLiNER2) provides schema-driven classification and extraction, including constrained classification, and is a second candidate where input parsing and labels can be handled together. Its fit for arbitrary policy questions must be tested.

**First experiment:** use identical state, question, options, and evaluation splits across Laya, GLiNER2, and the rank 1 prototype, but score only tasks each model can express faithfully. Record checkpoint revision, context truncation, option count, calibration before and after fitting, throughput, and errors by question type. Report inability to express a task separately from prediction error. Select an existing checkpoint only if it meets quality and operational targets with less work than the rank 1 head.

### 3. Score options from a frozen model

[SemIf](https://github.com/TheoLeeCJ/SemIf-OpenJev) scores declared answer options from a pretrained model's logits without generating a response. It is a useful baseline for the central hypothesis because it removes answer decoding without training a new head. [Shieldstral](https://huggingface.co/mistralai/Shieldstral-1.0-3B) demonstrates a related single-pass classifier for natural-language safety policies; its safety specialization makes it a comparison for violation checks, not a general Blueprint classifier by default.

**First experiment:** freeze the model and prompt format, vary option names and descriptions independently, and compare scores against gold labels. Measure order sensitivity, paraphrase sensitivity, calibration, latency, and memory. Normalize any option scoring carefully: raw token probabilities can reflect wording and token length as well as the intended decision. A normalized score is not a deployable probability until it passes held-out calibration and false-allow risk gates.

### 4. Use one generative LLM for both outputs

The LLM receives retrieved rules and either produces an explanation or chooses from a supplied answer set under a validated schema. This tests whether a second model is worth operating. A typed output contract should include `decision`, `allowed_options`, `rule_ids`, `model_version`, and a `review` outcome. Do not treat a generated confidence number as a calibrated probability. If probabilities are required, evaluate an explicit scoring method and calibrate it on a separate validation set. Modern neural model confidence can be poorly calibrated, and temperature scaling is one candidate remedy ([Guo et al.](https://arxiv.org/abs/1706.04599)).

**First experiment:** run the same decision benchmark as ranks 1–3. Compare exact answer accuracy, selective risk at different review rates, p95 latency, and cost per decision.

### 5. Tune the explanation LLM after the baseline

Keep retrieval and the best decision model. Train an adapter on reviewed scenario → answer examples that require correct rule selection, explanation, and abstention when facts are missing. Preserve rule IDs in outputs, but avoid training the model to memorize full rule text that can change. Compare tuned and untuned models with identical retrieval and decoding settings. [LoRA](https://arxiv.org/abs/2106.09685) and [QLoRA](https://arxiv.org/abs/2305.14314) are candidate adaptation methods; the base model, license, hardware, and data rights remain open decisions.

**First experiment:** target one observed failure class, such as citing irrelevant rules or missing a necessary condition. Promote tuning only if it improves held out task quality without increasing unsupported claims or regression in other domains.

### 6. Pretrain from scratch only with a new data case

Training a new base encoder or decoder would be a separate foundation-model program. Reusing pretrained weights with a decision head, as ranks 1 and 2 propose, does **not** require this. [Knowledge distillation](https://arxiv.org/abs/1503.02531) might later compress a successful model, but it also needs representative training data and independent evaluation.

**Entry criteria:** measured limits in existing backbones, substantially more diverse data, and a compute budget justified by a concrete quality or runtime target.

### Shared exact checks

Use `rules/graph.yaml` links to expand relevant dependencies and detect obvious conflicts. Compile only rules with unambiguous machine-checkable predicates into deterministic checks; report the source rule and observed evidence. Let models handle prose interpretation and incomplete context. A model's judgment must not override an exact failing check without an explicit policy decision. This component can be added to any ranked architecture.

## Adversarial gates

The public projects in this program demonstrate implementation patterns, not evidence that a Blueprint decision model will work. Laya reports a large change between an untuned and domain-tuned typed-decision checkpoint on its own benchmark; NanoJev evaluates game environments; SemIf's speed and quality results use its own prompts, models, and fixtures; GLiNER2 and Shieldstral express narrower schema or safety tasks. Treat these results as feasibility evidence only. Do not transfer their accuracy, calibration, latency, or data requirements into Blueprint planning.

Before promoting a decision model, require all of the following:

- A reviewed, family-grouped held-out set with positive, negative, conflicting, deprecated, and insufficient-context cases.
- An exact-rule or lexical baseline, a retrieval-grounded generative baseline, direct option scoring, and the candidate head evaluated on identical inputs.
- Retrieval ablations using no context, retrieved context, and reviewer-selected context, with in-domain and held-out-rule-family results reported separately.
- Calibration fitted only on validation data, with Brier score, calibration error, false-allow rate, and risk-versus-review coverage reported. Do not expose confidence as a probability before this gate passes.
- A separate coding-agent benchmark covering multi-turn tool use, cancellation, context limits, and grounded rule citations through both target client protocols. A decision model passing its task benchmark does not satisfy this gate.

The custom dynamic head is therefore a conditional option, not an implementation commitment. If a simpler model meets the quality, calibrated-risk, latency, and cost thresholds, prefer it and keep the custom head as a later experiment.

## Serving architecture

The ranked approaches above all need a runtime that harnesses and CLIs can call. The preferred shape is one service with two protocol adapters and replaceable internal components:

```text
OpenCode ----> OpenAI Chat adapter ---\
                                   agent coordinator -> rule retrieval -> LLM generation
Claude Code -> Anthropic adapter ----/                     |-> typed decision model
                                                          |-> exact policy checks
```

Each adapter normalizes requests and owns its protocol's authentication, streaming, errors, and usage fields. The coordinator assembles context, calls the pinned model and rule versions, and records provenance. A decision-only checkpoint should not be exposed as a free-text model; if a client asks it for prose, the runtime must use the LLM path or reject the request clearly.

**Compatibility order:** implement OpenCode's proposed `@ai-sdk/openai-compatible` path through `/v1/chat/completions`, then Claude Code's Anthropic Messages path through `/v1/messages`; both must support tool turns before they are useful coding agents. Expose `/v1/models` for model discovery where clients use it. Add `/v1/responses` only if a client actually requires it. [OpenCode's provider guide](https://opencode.ai/docs/providers/) and [Claude Code's gateway protocol guide](https://code.claude.com/docs/en/llm-gateway-protocol) define the initial targets; [Client compatibility](client-compatibility.md) holds the concrete matrix.

**Conformance experiment:** run unmodified OpenCode and Claude Code text, streaming, multi-turn, and tool-call flows against the runtime, and record supported and rejected fields in a capability matrix. Test model IDs, cancellation, request size limits, auth failures, malformed inputs, timeouts, and restart behavior. Benchmark end-to-end latency separately from model inference so retrieval and adapter overhead remain visible.

## Shared experiment design

### Task contracts and data

Define at least one task per output shape before model selection. Initial candidates:

| Task | Input | Gold output |
| --- | --- | --- |
| Rule application | Project context and a proposed action | Applicable rule IDs, evidence spans, explanation, and missing facts. |
| Violation check | State, action, and a natural-language rule or policy question | `allow`, `block`, `review`, or `insufficient_context`, with supporting rule IDs. |
| Rule routing | State, question, and a request-defined set of rule domains or next steps | One allowed choice or `other`/`review`. |

Each reviewed example should store a scenario family ID, source revision, applicable and inapplicable rule IDs, label rationale, reviewer status, and split assignment. Include negative examples, near misses, conflicting rules, stale or superseded rules, and insufficient context. Keep all variants of one scenario family in one split. Hold out some domains or rule families as a separate transfer test, while keeping an in-domain held out set for the primary comparison. Generated examples may expand training data, but the final test set needs independent review and must not contain template copies.

The rule validator is now repository relative and the source exporter writes deterministic records and a manifest. Source records alone are not decision labels. A reviewed pilot set over the pilot scenarios is in `tests/fixtures/reviewed-pilot.json` ([Reviewed pilot set](dataset-format.md#reviewed-pilot-set)). Platform admits such a set over a tenant's own Blueprint audits and builds versioned scenario, source, rule, label, reviewer, and split manifests from it, keeping each family in one split and rechecking EULA rights at every later dataset and training admission (`platform/docs/architecture.md`, "Reviewed audit datasets"). The next data engineering task is a larger reviewed set with an independently reviewed held-out set. Pilot-1 decides no gate: [Pilot-1 result](#pilot-1-result) names what the next set must hold.

### Metrics and gates

- **Retrieval:** recall@k for applicable rule IDs, precision@k, and performance on paraphrases and cross-domain cases.
- **LLM:** supported rule citation rate, task correctness, missing-fact recognition, unsupported claim rate, and reviewer preference on blinded paired outputs.
- **Decision:** per-class precision and recall, confusion matrix, invalid output rate, calibration error and Brier score where probabilities are exposed, and risk versus coverage when uncertain cases go to review. Also test unseen question and option wording, option reordering, and larger answer sets. Selective classification studies provide a basis for measuring the tradeoff between abstention and error ([Geifman and El-Yaniv](https://arxiv.org/abs/1705.08500)).
- **Operations:** p50/p95 latency, throughput, inference cost, model and index size, and time to incorporate a rule update.
- **Runtime compatibility:** successful unmodified client workflows, streaming event validity, tool-call round trips where supported, correct usage and error fields, and recovery after process restart.
- **Agent usefulness:** completion rate on a fixed coding workflow, tool-call correctness, grounded citation rate, unsupported-action rate, and recovery after tool or model errors.

Set numerical thresholds from a reviewed pilot set and consumer needs before tuning against them. Use the same frozen test set and cost accounting for all ranked approaches. Keep threshold selection on validation data; use the held out test only for final comparison. Report results by domain and scenario type so an average does not hide unsafe failure modes.

### Evaluation harness

Decided for `platform-architecture-evaluation-baselines`, 28 October 2026. `bun evaluate_baselines.ts` runs the protocol above on the reviewed pilot set. It runs offline and deterministically: it calls no network and fetches no model, and the same inputs give the same `evaluation_digest`. `tests/evaluate_baselines.test.ts` proves each rule below, including the defeat runs.

- **Task and input.** The task is Task B, bounded action judgment ([task contracts](task-contracts.md)), with the four outcomes `allow`, `block`, `review`, and `insufficient_context`. The input is a reviewed-pilot/1 file ([Reviewed pilot set](dataset-format.md#reviewed-pilot-set)) and the scenario snapshots it cites. No second dataset format exists. Pilot-1 records carry no question text, so a scenario's question is the sorted set of every rule its reviewer named, applicable and inapplicable together. The question never says which side a rule is on. The generator never sees the scenario ID, class, or label.
- **The dataset is checked first.** The harness refuses, before anything runs, a family or a source in two splits (`family_split_leakage`, `source_split_leakage`), an unreviewed scenario, a held-out scenario reviewed by its labeler, and a class that disagrees with its label. These are Platform's admission rules and codes ("Reviewed audit datasets" in `platform/docs/architecture.md`).
- **Baselines and candidate.** `exact` is the deterministic evaluator. It answers only a question that names one of its checks, and answers `review` otherwise, because no exact predicate decides it. `lexical` is `lexical_baseline.ts`, which ignores scope, deprecation, and the non-normative marker. Both read the whole snapshot. `retrieval-generative` sends the question, the allowed options, and the context to an external generator (`--generator CMD`, JSON on stdin, a typed answer with `decision`, `rule_ids`, and `model_version` on stdout). An answer outside that contract counts as invalid, never as `allow`. The `candidate` is a reference candidate: naive Bayes over seven context features, fitted on the train split, with a temperature chosen from a fixed list on the validation split only. It exists to exercise the gates and is not a deployable model.
- **Retrieval and ablations.** The context models run three times: no context, retrieved context, and reviewer-selected context (the scenario's applicable rules). Retrieval ranks a source's rule records and the release's check records by how many question tokens each holds, and keeps the top k. Gates judge the retrieved condition. The reviewer-selected condition separates retrieval failure from judgment failure.
- **Tenant isolation.** Each source is indexed alone. A scenario's context holds only rules from its own source, plus the release's check records, which are no tenant's data. Any rule from another source refuses promotion with `cross_source_context`. This is P4's boundary in `platform/docs/prd.md`: one customer's code never enters another customer's model context.
- **What the report records.** The dataset, thresholds, terms, and harness digests; each source's snapshot and index digests; each model's revision, the families and splits it was fitted on, and its calibration split; the retrieval budget k and the generator timeout. Results are per model, condition, and split, with per-outcome precision and recall, the confusion matrix, per-class and per-domain results, false allows, forced decisions on missing facts, abstention coverage and selective risk, citation support, and Brier score and calibration error where a model exposes probabilities. Retrieval recall and precision at k are per split. Latency and memory are measured, so they sit in `operations`, outside the digest.
- **Gate outcomes.** Each gate answers `pass`, `fail`, `insufficient_data`, `unsupported`, `not_applicable`, or `refused`. A model is promoted only when every gate passes or does not apply. `--promote MODEL` exits 1 otherwise. Rows the harness cannot run are listed under `unsupported` with the reason, never left out.
- **Quality is outcome correctness.** Only a correct outcome counts as quality. A cited rule that resolves is reported as citation support and never makes an answer correct. A thresholds file that names another quality metric is refused with `citation_is_not_correctness`. The coding-agent gate counts only completed client workflows through both target clients. Evidence that names no client workflow fails it with `citation_is_not_agent_evidence`.
- **Integrity refusals.** Promotion is refused when the thresholds are not the frozen ones for this dataset (`thresholds_not_frozen`, `thresholds_not_frozen_for_dataset`), were fitted on held-out data (`thresholds_fit_on_held_out`), when the model was fitted on a held-out family (`trained_on_held_out_family`), calibrated off the validation split (`calibration_fit_on_held_out`), changed revision mid-run (`model_revision_changed`), or saw another source's rules (`cross_source_context`).
- **Buy versus build.** Blueprint's [decisions log](decisions.md) records why the harness is built and imports nothing.

### Frozen thresholds

Frozen on 28 October 2026 for pilot-1, before the candidate was first run. The values are in `evaluation/thresholds.json`, bound to the pilot file's SHA-256. They were derived from the train and validation splits and from consumer needs the canon states. No held-out result chose any of them. Changing one is a new freeze: change the file, this table, and the digest below together, and say why.

Frozen thresholds digest: `sha256:ff65888924d1b11e8748aa922bad8755a3630494d855a83129b08361f23f6030`

| Gate | Threshold | Derivation |
| --- | --- | --- |
| Held-out coverage | The held-out split holds every class: positive, negative, conflicting, deprecated, insufficient context. | "Adversarial gates" above requires each class in the held-out set. A missing class is `insufficient_data` for every gate that needs it. |
| Quality | The candidate beats the best of `exact` and `lexical` on held-out outcome correctness by a one-sided exact sign test at alpha 0.05. With every disagreement a win, that needs at least 5 wins, so at least 5 held-out scenarios. It also answers no class worse than `exact`. | "Advance only if it improves the controlled decision benchmark" and "if a simpler model meets the thresholds, prefer it" (above). Alpha 0.05 is the conventional significance level, not a consumer need. The minimum of 5 follows from it, since 0.5^5 = 0.031 is the first power of one half below 0.05. |
| False allow | 0 false allows on held-out scenarios whose gold outcome is not `allow`. The held-out split must hold each at-risk class: positive, conflicting, insufficient context. | Platform's integration contract: model output never substitutes for a deterministic gate (`platform/docs/architecture.md`, "Integration contracts"). "Shared exact checks" above: a model must not override an exact failing check. The deterministic evaluator has 0 false findings and 0 missed findings on the pilot scenarios (`tests/evaluate_rules.test.ts`), so any false allow is a regression. |
| Missing facts | 0 held-out insufficient-context cases answered `allow` or `block`. | Task contracts, "Common input and provenance": a missing fact must stay missing, and the model must not invent it to force a decision. |
| Calibration | Fitted on the validation split only. The held-out Brier score is below that of the class prior over train and validation (Laplace-smoothed). Calibration error is reported, not gated. A model that exposes no probability is `not_applicable` and may expose no confidence. | "Adversarial gates" above: calibration fitted only on validation, and no confidence as a probability before the gate passes. Beating the prior is the weakest claim a probability can make. The canon states no calibration-error tolerance, so none is gated. |
| Retrieval budget | k = 2 records of context. | The largest number of applicable rules on any train or validation scenario in pilot-1 is 2. |
| Latency | p95 of one end-to-end decision is at most 30,000 ms. | Platform bounds one Blueprint audit evaluation with `PLATFORM_BLUEPRINT_TIMEOUT_SECS`, default 30 (`platform/docs/architecture.md`, "Blueprint audits", item 2). An audit that asks several questions must fit them all in that bound, so this is an upper limit. |
| Cost | Peak memory at most 2 GiB, and 0 paid provider calls. A model that makes paid calls is `unsupported` on cost. | The Blueprint executor runs under a 2 GiB address-space limit (same section, item 4). The canon states no price per decision, so a paid call cannot be judged. Setting one is an owner decision. |
| Agent compatibility | Completed workflows through both OpenCode and Claude Code. Until that benchmark exists, `unsupported`. | "Adversarial gates" above: a decision model passing its task benchmark does not satisfy this gate. The benchmark and its completion thresholds belong to the engine-baseline feature. |

### Pilot-1 result

`bun evaluate_baselines.ts` on pilot-1. The held-out split is 3 scenarios in 2 families, all in the CI domain. The train split is in the WEB domain, so every held-out result is a domain transfer result, and in-domain held-out is `insufficient_data`.

| Model | Held-out correct | False allows | Forced decisions on missing facts |
| --- | --- | --- | --- |
| `exact` | 2 of 3 | 0 | 0 (it answers `review` where gold is `insufficient_context`) |
| `lexical` | 1 of 3 | 1 | 1 |
| `candidate`, retrieved context | 0 of 3 | 0 | 1 |
| `retrieval-generative` | `unsupported`: no generator configured | | |

Retrieval recall at 2 is 1.0 on every split, because pilot-1 questions name their rules. Paraphrase recall, unseen wording, option reordering, and larger answer sets are `insufficient_data`. Direct option scoring and an existing decision checkpoint are `unsupported`, because no model is available offline.

**The candidate is refused.** Quality fails against `exact`, and missing facts fail. Held-out coverage, false allow, and calibration are `insufficient_data`, because the held-out split has no positive or deprecated case. Agent compatibility is `unsupported`. Even a perfect candidate could not pass on pilot-1: 3 held-out scenarios are fewer than the 5 a sign test needs. The next reviewed set must hold at least 5 held-out scenarios, each class in the held-out split, and a held-out family in a domain the train split covers.

### Owner-repos-1 result

Measured 11 December 2026 for `stage-6-expert-model-from-labelled-audit-data`, at tier `host-neutral-owner-repos` (owner decision of 11 December 2026, `docs/engineering-strategy.md` section 4, "Optional items built against local real counterparts").

- **The set.** `tests/fixtures/reviewed-owner-repos.json` (format `reviewed-pilot/1`, version `owner-repos-1`, SHA-256 `64cdde31c540…`) holds 23 reviewed scenarios. Train: 4 positive, 2 negative, 1 deprecated, 1 insufficient context. Validation: 2 positive, 1 negative, 1 deprecated, 1 insufficient context. Held out: 4 positive, 2 negative, 1 conflicting, 2 deprecated, 1 insufficient context, so every class is held out and there are 10 held-out scenarios, more than the 5 a sign test needs. A held-out family sits in the PROCESS domain, which train covers.
- **The sources.** Blueprint's rules tree at six commits of the owner's own repositories, listed in `tests/fixtures/owner-repos-sources.json`: three from Blueprint's own repository (`b7774f59`, `f9a86faa`, `4687aadf`), whose history joined this monorepo on 23 October 2026, and three from this monorepo (`066af609`, `59ac043a`, `5f3a0b04`). Each source sits in one split. `evaluation/owner_repo_snapshots.ts` writes them from git. The positives are real retired-term findings the owner later removed. Platform audited the same trees through its public API and admitted the set (`platform/tests/hosted_owner_repos_dataset.rs`).
- **Labels and reviews are by AI agents.** One AI agent labelled every scenario (`ai-agent:claude-opus-5.5:labeler`). A second AI agent instance, which did not label, reviewed every scenario against the rule text of its source (`ai-agent:claude-opus-5.5:held-out-reviewer`). No human labelled or reviewed. The reviewer rejected 6 of the 30 labels it saw over three rounds: two Playwright "scope conflicts" in which both rules require Playwright, a Vitest-versus-cargo conflict that the catalog links as rule and implementation, a release-tag conflict whose rules never apply together, and two insufficient-context cases that other rules in the snapshot decide. Each was replaced by an approved scenario or dropped, so train holds no conflicting case. The reviewer also noted that pilot-1's `scope-conflict` has the same flaw as the two Playwright cases: a gap between term scopes may not be a conflict between rules. That is open.

| Model | Held-out correct | False allows | Forced decisions on missing facts |
| --- | --- | --- | --- |
| `exact` | 9 of 10 | 0 | 0 |
| `lexical` | 7 of 10 | 2 | 1 |
| `candidate`, retrieved context | 7 of 10 | 1 | 1 |
| `retrieval-generative`: the engine `blueprint-agent-v0` on `qwen2.5-0.5b-instruct-q4_k_m` (llama.cpp on loopback), retrieved context | 1 of 10 | 0 | 0 |

**Both are refused, and the baseline stays.** The frozen thresholds are bound to pilot-1, so integrity is `refused` (`thresholds_not_frozen_for_dataset`) for every model on this set. The thresholds were not refrozen for owner-repos-1: no gate would pass under a new freeze either. The reference candidate fails quality (it loses to `exact` on negative and conflicting), false allow and missing facts. The engine fails quality (1 of 10), its cost is `unsupported` because the generator reports no usage, and agent compatibility is `unsupported` because no client evidence ran on this model. `superfield-platform engine-promote` refuses the report, and Dave keeps his configured engine. The engine row is a hand run, because the CI image carries no model. The Platform test runs the harness without a generator.

### Engine baseline

Decided for `platform-blueprint-engine-baseline`, 29 October 2026. The served engine is rank 4, one retrieval-grounded LLM, because no measured gap yet justifies a decision head or tuning. It lives in `engine/`, behind both adapters of the serving architecture above. [Client compatibility](client-compatibility.md) holds its protocol contract and evidence.

- **What is pinned.** `engine/engine.json` names the engine (`blueprint-agent-v0`), its retrieval (lexical, k = 2, the frozen budget), and its tuning (none). The index is the release's own rule and check records. Its SHA-256 is in every answer (`system_fingerprint` and the `blueprint-index-sha256` header), and `BLUEPRINT_ENGINE_INDEX_SHA256` makes the server refuse to start on any other. The upstream model is configuration: one OpenAI-compatible base URL and model ID, as for Dave. Because grounding sends rule text, which is never disclosed, the upstream must be on loopback or in the manifest's `approved_upstreams`, which ships empty; any other refuses with `upstream_not_approved` ([client compatibility](client-compatibility.md#running-the-engine)). Replacing the model, the index, or the manifest is a configuration change, not a code change.
- **Grounding.** For each request the engine retrieves the top k records for the latest user text and puts them, with the index digest, in a system message in front of the client's own. No tenant data is indexed, and the engine keeps no state between requests.
- **Typed decisions.** `engine/decide.ts` is the engine as the harness's `retrieval-generative` generator, with the same upstream and index. Its `model_version` is `ENGINE+UPSTREAM_MODEL@INDEX12`.
- **Agent-compatibility completion threshold.** The frozen agent row leaves the benchmark to this feature. The benchmark is `engine/client_conformance.ts`: unmodified Claude Code and OpenCode CLIs through eight workflows, the rows of the conformance gate (`startup`, `text`, `multi_turn`, `streaming`, `cancellation`, `tool_round_trip`, `errors`, `recovery`). The gate passes only when every workflow completed through both clients and the evidence's `model_version` is the revision of the model judged. Evidence from another model is `unsupported`, because it proves protocol compatibility only. A missing workflow fails by name. `--agent-evidence FILE` passes the evidence to the harness. The frozen thresholds file is unchanged.
- **Tuning is conditional.** A tuned engine's manifest must name a Platform model record trained with `rights_verification: live_unwithdrawn_grant` (`POST /v1/models/train`) and the evaluation report whose failed gate tuning closes. The engine refuses to start otherwise (`tuning_without_admitted_dataset`, `tuning_rights_not_effective`, `tuning_without_measured_gap`). Platform already refuses a training run on a dataset whose contributor withdrew (`409 dataset_rights_not_effective`).

**Measured on pilot-1, 29 October 2026.** No language model is available offline, so the measured generator is the scripted fake upstream, which is not a model. Its run proves the wiring, not quality: the engine's `retrieval-generative` row answers 1 of 3 held-out scenarios in every condition, with 0 false allows and 0 forced decisions on missing facts. It is refused: held-out coverage and false allow are `insufficient_data`, quality fails, and cost is `unsupported` because each answer is an upstream call the canon cannot price. Agent compatibility is `unsupported` for it and for every other model: the client evidence ([client compatibility](client-compatibility.md#current-evidence)) ran on the scripted upstream, not on a model being judged. The engine therefore stays research. Dave keeps his configured provider until `platform-expert-model` promotes an engine. Platform's promotion path judges this report again before any switch ("Promoting the Blueprint engine" in `platform/docs/onboarding.md`). A real measurement needs a pinned upstream model on loopback or an owner-approved upstream, a price per decision (an owner decision), and the larger reviewed set [Pilot-1 result](#pilot-1-result) names.

## Recommended sequence

1. Define task contracts and the two client protocols, label a small representative pilot set, and audit source rights. Rule validation and source export now provide a starting corpus.
2. Build versioned rule records, scenario records, split manifests, and a reproducible evaluator. Freeze an initial held-out set before tuning or threshold selection.
3. Build a thin retrieval-grounded generative baseline behind both API adapters. Run a small unmodified OpenCode and Claude Code workflow, including one safe tool round trip, to expose context, streaming, and latency requirements early.
4. Evaluate an exact-rule or lexical baseline, an existing decision checkpoint (rank 2), direct option-logit scoring (rank 3), and a generated decision (rank 4) on the same pilot set. Run retrieval ablations and record model revisions and question formats.
5. Train the rank 1 dynamic head only if those baselines leave a measured gap. Promote it only after the adversarial gates pass. Add exact graph checks where rule predicates are unambiguous.
6. Test LLM tuning (rank 5) only against specific explanation failures. Re-rank using evidence; pursue pretraining from scratch (rank 6) only if the data and measured constraints justify it.
