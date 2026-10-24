"""Tests for the deterministic evaluator against the pilot scenario set and the lexical baseline."""
import json
import os
import subprocess
import sys
import tempfile
import unittest

import yaml

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, REPO)
import evaluate_rules  # noqa: E402
import lexical_baseline  # noqa: E402

SCENARIOS = os.path.join(REPO, "tests", "scenarios")
NAMES = sorted(n for n in os.listdir(SCENARIOS) if os.path.isdir(os.path.join(SCENARIOS, n)))
KEY = ("file", "line", "rule_id", "rule_ref", "subject", "evidence")


def labelled(name):
    with open(os.path.join(SCENARIOS, name, "expected.yaml")) as fh:
        return sorted(tuple(f[k] for k in KEY) for f in yaml.safe_load(fh)["findings"])


def snapshot(name):
    return os.path.join(SCENARIOS, name, "snapshot")


def evaluator_keys(name, terms_file=None):
    result = evaluate_rules.evaluate(snapshot(name), terms_file)
    return sorted(tuple(f[k] for k in KEY) for f in result["findings"])


def labelled_triples(name):
    return sorted({(f[0], f[4].split(".")[0], f[5]) for f in labelled(name)})


class PilotScenarioTest(unittest.TestCase):
    def test_pilot_set_has_scenarios(self):
        self.assertGreaterEqual(len(NAMES), 4)

    def test_evaluator_equals_labels_on_every_scenario(self):
        for name in NAMES:
            with self.subTest(scenario=name):
                self.assertEqual(evaluator_keys(name), labelled(name))

    def test_baseline_is_worse_than_the_evaluator(self):
        # The baseline flags the allowed contexts, so it disagrees with the labels where the evaluator agrees.
        wrong = [n for n in NAMES if set(lexical_baseline.baseline(snapshot(n))) != set(labelled_triples(n))]
        self.assertTrue(wrong, "the baseline matched every label, so the pilot set cannot tell it from the evaluator")
        for name in ("allowed-contexts", "out-of-scope-and-mixed"):
            extra = set(lexical_baseline.baseline(snapshot(name))) - set(labelled_triples(name))
            self.assertTrue(extra, f"{name}: the baseline should raise false findings")

    def test_baseline_misses_nothing_the_labels_name(self):
        for name in NAMES:
            missed = set(labelled_triples(name)) - set(lexical_baseline.baseline(snapshot(name)))
            self.assertFalse(missed, f"{name}: baseline missed {missed}")


class ReportShapeTest(unittest.TestCase):
    def test_findings_are_marked_deterministic_and_carry_the_fields(self):
        result = evaluate_rules.evaluate(snapshot("retired-in-normative-text"))
        self.assertTrue(result["findings"])
        for f in result["findings"]:
            self.assertIs(f["deterministic"], True)
            self.assertEqual(f["source"], "deterministic")
            for k in KEY:
                self.assertTrue(f[k] not in (None, ""), k)

    def test_unchecked_rules_are_not_evaluated_and_never_passed(self):
        result = evaluate_rules.evaluate(snapshot("clean"))
        self.assertEqual(result["findings"], [])
        numbers = {r["rule"] for r in result["not_evaluated"]}
        self.assertEqual(numbers, {"CI-T-001", "CI-T-002"})
        for r in result["not_evaluated"]:
            self.assertEqual(r["status"], "not evaluated")
            self.assertNotIn("pass", json.dumps(r).lower())
        self.assertNotIn("passed", json.dumps(result).lower())

    def test_a_rule_a_check_covers_leaves_the_not_evaluated_list(self):
        check = {"run": lambda s, t: [], "covers": ["CI-T-001"]}
        original = dict(evaluate_rules.CHECKS)
        evaluate_rules.CHECKS["covering"] = check
        try:
            numbers = {r["rule"] for r in evaluate_rules.evaluate(snapshot("clean"))["not_evaluated"]}
        finally:
            evaluate_rules.CHECKS.clear()
            evaluate_rules.CHECKS.update(original)
        self.assertEqual(numbers, {"CI-T-002"})

    def test_cli_prints_findings_and_exits_one(self):
        script = os.path.join(REPO, "evaluate_rules.py")
        run = subprocess.run(
            [sys.executable, script, snapshot("retired-in-normative-text")], capture_output=True, text=True
        )
        self.assertEqual(run.returncode, 1)
        self.assertIn(
            "[deterministic] retired-terms rules/implementations/rs/web-rs.yaml:8 "
            "retired_terms.yaml#scopes/all-rules WEB-RS-001.description names Leptos",
            run.stdout,
        )
        self.assertIn("not evaluated: 3 rules", run.stdout)

    def test_cli_exits_zero_on_a_clean_snapshot_and_two_on_a_missing_one(self):
        script = os.path.join(REPO, "evaluate_rules.py")
        self.assertEqual(subprocess.run([sys.executable, script, snapshot("clean")], capture_output=True).returncode, 0)
        self.assertEqual(subprocess.run([sys.executable, script, "/nonexistent-snapshot"], capture_output=True).returncode, 2)

    def test_current_catalog_evaluates_clean(self):
        result = evaluate_rules.evaluate(REPO)
        self.assertEqual(result["findings"], [])
        self.assertTrue(result["not_evaluated"])


class DefeatRunTest(unittest.TestCase):
    def test_weakened_retired_terms_predicate_fails_the_labels(self):
        # Defeat run: a terms file that retires nothing must make the label comparison fail.
        with tempfile.NamedTemporaryFile("w", suffix=".yaml", delete=False) as fh:
            yaml.safe_dump({"scopes": [{"name": "all-rules", "files": ["rules/blueprints/*.yaml"], "terms": ["zzz"]}]}, fh)
        try:
            self.assertNotEqual(evaluator_keys("retired-in-normative-text", fh.name), labelled("retired-in-normative-text"))
        finally:
            os.unlink(fh.name)


if __name__ == "__main__":
    unittest.main()
