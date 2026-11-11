# Deterministic evaluator

`evaluate_rules.ts` runs the checks that have an unambiguous machine-checkable predicate on a snapshot. It never calls a model. Platform's blueprint audit pins a Blueprint release and uses these findings as the rule-based part of an audit. A later model finding is told apart by the `deterministic` mark.

## Input

A snapshot is a directory. The retired-terms check reads the snapshot's `rules/blueprints/` and `rules/implementations/` trees. The loop still reads the live rules from `BLUEPRINT_PATH`. The evaluator does not change that contract.

```sh
bun evaluate_rules.ts SNAPSHOT [--json] [--verbose] [--terms FILE]
```

<!-- SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) DOC: state that a snapshot with no rules is a failure (nothing evaluated) and give its exit status; also say so in the `not evaluated` paragraph under Output. -->
The exit status is 0 with no findings, 1 with findings, and 2 for a bad snapshot or bad arguments.

The evaluator was `evaluate_rules.py` until 28 October 2026 (`blueprint-tooling-to-bun-typescript`). The bun version prints the same bytes, so the same snapshot and terms file give the same `--json` output and digest. It imports `retired_terms.ts` and `tooling/`, and `yaml` from `node_modules` or `NODE_PATH`. `bun build evaluate_rules.ts --target=bun` bundles all of it into one file, which is what a Platform release carries. `bun evaluate_rules.ts --runtime` prints the bun and `yaml` versions it runs with, as JSON, and evaluates nothing. Platform records them in each audit report.

## Output

Each finding names the check (`rule_id`), the `file`, the `line`, the `rule_ref` that bans the evidence, the `subject` rule and field, and the `evidence`. Each finding carries `deterministic: true` and `source: deterministic`.

A rule in the snapshot's catalog that no check covers is listed as `not evaluated`. The evaluator has no `passed` status for a rule, because absence of a finding on an unchecked rule proves nothing.

## Checks

| Check           | Predicate                                                                                    |
| --------------- | -------------------------------------------------------------------------------------------- |
| `retired-terms` | A retired term from `retired_terms.yaml` in the normative text of a non-deprecated rule. |

A check is added to `CHECKS` in `evaluate_rules.ts` only when its predicate is unambiguous. A check that decides a catalog rule lists the rule's number in `covers`. That rule then leaves the not-evaluated list.

## Pilot scenarios and baseline

`tests/scenarios/<name>/` holds a `snapshot/` and a hand-labelled `expected.yaml`. `tests/evaluate_rules.test.ts` asserts that the evaluator's findings equal the labels. `lexical_baseline.ts` picks rules by keyword and ignores scope, deprecation, and the non-normative marker. The test asserts that the baseline raises false findings the evaluator does not. The model tracks stay research until the false-allow gate passes.
