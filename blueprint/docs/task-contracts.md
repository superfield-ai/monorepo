# Initial task contracts

Status: draft for a reviewed pilot set. These contracts define what to label and measure before choosing a model or promising a runtime capability. The rule catalog is authoritative; labels require human review of concrete scenarios.

## Common input and provenance

Every task receives a `scenario_id`, a project state or excerpt, the user's question or proposed action, and a pinned rule-corpus revision. Optional fields may include stack, deployment context, known constraints, and allowed answer options. The evaluator stores the scenario family ID, source rule IDs, evidence spans, reviewer and review status, and split assignment. A missing fact must stay missing; the model must not invent it to force a decision.

The runtime may accept these tasks through prompts, but the internal task type and output schema should remain explicit. Model-generated prose and typed decisions are evaluated separately.

## Task A: grounded guidance

**Question:** Given a project situation or proposed change, which blueprint guidance applies, and why?

- **Input:** scenario text, question, optional stack, corpus revision.
- **Output:** concise answer; applicable rule IDs; evidence connecting each rule to the supplied facts; missing facts or conflicts; outcome `answered` or `needs_context`.
- **Gold label:** reviewed applicable and inapplicable rule IDs, acceptable explanation points, and required missing-fact questions.
- **Failure examples:** citing a rule that is not relevant, claiming the project violates a rule without evidence, missing an implementation-specific exception, or presenting a deprecated rule as current.
- **Pilot metric:** applicable-rule recall and precision, supported citation rate, unsupported claim rate, and reviewer agreement on the answer.

Initial test case: a web client imports a server-only module. The candidate source family includes `ARCH-T-001`, `ARCH-P-001`, and `ARCH-D-001`. The gold label must still be reviewed against the complete scenario; the rule IDs alone are not a finished training example.

## Task B: bounded action judgment

**Question:** Does a proposed action satisfy a named blueprint constraint given the supplied state?

- **Input:** state, proposed action, one natural-language question, rule context, and allowed outcomes `allow`, `block`, `review`, `insufficient_context`.
- **Output:** exactly one allowed outcome, supporting rule IDs and evidence, and a probability distribution over the allowed outcomes only when calibrated and validated. `review` means a human judgment is required; `insufficient_context` means the supplied facts cannot decide the question.
- **Gold label:** reviewer-approved outcome and rationale; separately record whether an exact machine check can decide the case.
- **Failure examples:** `allow` for a direct rule violation, `block` based on an unstated fact, or a confident outcome for contradictory evidence.
- **Pilot metric:** per-outcome precision and recall, false-allow rate, calibration and Brier score when probabilities are exposed, and error versus review coverage.

Initial test case: a browser build imports server code. `ARCH-P-001` and `ARCH-D-001` supply candidate constraints. Add near misses where the shared module contains types only, and incomplete cases where the import path or build target is unknown.

## Task C: request-defined routing

**Question:** Which next step or rule domain best fits the supplied state?

- **Input:** state, question, and caller-defined option IDs with natural-language descriptions. Include an explicit `other` or `review` choice where the list may be incomplete.
- **Output:** exactly one supplied option ID and, when validated, probabilities for the supplied options.
- **Gold label:** reviewed option under the request's exact option set, plus rationale.
- **Failure examples:** returning an option absent from the request, relying on an option name while ignoring its description, or changing the choice when options are reordered without a semantic change.
- **Pilot metric:** accuracy and calibration on seen and unseen question wording, option descriptions, option orderings, and answer-set sizes.

Initial test case: route a proposed dependency addition to architecture review, security review, or no review using the full proposal context. `ARCH-P-003` is a candidate source rule, not an automatic gold label.

## Evaluation and release gate

Keep all variants of one scenario family in one split. Reserve an independently reviewed held-out set before training or threshold selection. Include positive, negative, conflicting, missing-context, and deprecated-rule cases. Compare against a lexical rule baseline, a retrieval-grounded LLM, direct option-logit scoring, and an encoder with a dynamic decision head. Evaluate retrieval and judgment separately so a missing retrieved rule is not misdiagnosed as model reasoning failure.

Numerical acceptance thresholds for Task B are frozen for pilot-1 in the research program ([Frozen thresholds](research-program.md#frozen-thresholds)), and `evaluate_baselines.ts` judges them. Pilot-1 is too small to pass any of them, so these tasks remain research contracts and do not authorize automated enforcement of blueprint rules.

## Initial client inventory

The first two clients are **OpenCode** and **Claude Code**. Their [compatibility contract](client-compatibility.md) identifies different required protocols: OpenAI-style Chat Completions for the proposed OpenCode provider, and Anthropic Messages for Claude Code. Test both real clients against the runtime and record endpoints, streaming, tool calls, model selection, authentication, and multi-turn behavior. Until those tests pass, support is planned rather than verified.
