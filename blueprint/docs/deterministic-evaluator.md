# Deterministic evaluator

`evaluate_rules.py` runs the checks that have an unambiguous machine-checkable predicate on a snapshot. It never calls a model. Platform's blueprint audit pins a Blueprint release and uses these findings as the rule-based part of an audit. A later model finding is told apart by the `deterministic` mark.

## Input

A snapshot is a directory. The retired-terms check reads the snapshot's `rules/blueprints/` and `rules/implementations/` trees. The loop still reads the live rules from `BLUEPRINT_PATH`. The evaluator does not change that contract.

```sh
python3 evaluate_rules.py SNAPSHOT [--json] [--verbose] [--terms FILE]
```

The exit status is 0 with no findings, 1 with findings, and 2 for a bad snapshot.

## Output

Each finding names the check (`rule_id`), the `file`, the `line`, the `rule_ref` that bans the evidence, the `subject` rule and field, and the `evidence`. Each finding carries `deterministic: true` and `source: deterministic`.

A rule in the snapshot's catalog that no check covers is listed as `not evaluated`. The evaluator has no `passed` status for a rule, because absence of a finding on an unchecked rule proves nothing.

## Checks

| Check           | Predicate                                                                                    |
| --------------- | -------------------------------------------------------------------------------------------- |
| `retired-terms` | A retired term from `retired_terms.yaml` in the normative text of a non-deprecated rule. |

A check is added to `CHECKS` in `evaluate_rules.py` only when its predicate is unambiguous. A check that decides a catalog rule lists the rule's number in `covers`. That rule then leaves the not-evaluated list.

## Pilot scenarios and baseline

`tests/scenarios/<name>/` holds a `snapshot/` and a hand-labelled `expected.yaml`. `tests/test_evaluate_rules.py` asserts that the evaluator's findings equal the labels. `lexical_baseline.py` picks rules by keyword and ignores scope, deprecation, and the non-normative marker. The test asserts that the baseline raises false findings the evaluator does not. The model tracks stay research until the false-allow gate passes.
