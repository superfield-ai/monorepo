# Rule source export format

`bun export_rule_records.ts OUTPUT_DIR` writes `rules.jsonl` and `manifest.json`. This is a deterministic export of **source records**, not a labeled training or evaluation dataset. Run it only for internal preparation until the source-rights decision in [Source inventory](source-inventory.md#provenance-and-use-policy) is resolved.

Each JSONL record has `schema_version: 1`, `rule_id`, `rule_hash`, `domain`, `name`, `type`, `description`, `links`, `deprecated`, `details`, and `source`. The `source` object contains the repository-relative YAML path and its SHA-256 digest. `details` preserves optional rule fields such as problem, solution, tradeoffs, or diagrams without turning them into separate examples.

The manifest records the source-file list and hashes, skipped non-rule YAML, counts by rule type, a corpus SHA-256 over ordered source paths and bytes, and the SHA-256 of `rules.jsonl`. It contains no generation timestamp, so the same source files produce the same output bytes. The exporter rejects missing required fields or duplicate rule IDs and hashes.

`rules/implementations/rs/state-machine-rs.yaml` is exported through its `rules` list (IMPL-SM-RS records) like any other rule file; its orchestrator keys are not exported. `rules/graph.yaml` and `rules/changelog.yaml` remain supporting metadata and are not exported as duplicate rule examples.

The next dataset stage adds reviewed scenario records and family-based train, validation, and held-out splits. Those labels must not be inferred from a rule record's existence alone.

## Reviewed pilot set

`tests/fixtures/reviewed-pilot.json` (format `reviewed-pilot/1`, version `pilot-1`) is a small reviewed set over the pilot scenarios in `tests/scenarios`. Each scenario record has `scenario_id`, `family_id`, `source` (the pilot scenario it was labelled from), `class` (`positive`, `negative`, `conflicting`, `insufficient_context`, or `deprecated`), `split` (`train`, `validation`, or `held_out`), `applicable_rule_ids`, `inapplicable_rule_ids`, `label` (`outcome`, `rationale`, `missing_facts`), `labeler`, `reviewer`, and `review_status`. Every rule ID resolves in the evaluator's output for its source. Each family and each source sits in one split, every class appears, and each held-out scenario has a reviewer other than its labeler. `tests/reviewed_pilot.test.ts` checks all of this.

Platform admits the same records over a tenant's own audits, with `source_request_id` in place of `source` (`platform/docs/architecture.md`, "Reviewed audit datasets"). `evaluate_baselines.ts` evaluates the baselines and a candidate on this file ([Evaluation harness](research-program.md#evaluation-harness)). Its frozen thresholds are bound to the file's SHA-256, so any change to the set needs a new freeze.
