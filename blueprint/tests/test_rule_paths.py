"""Tests for the rule path consistency check."""
import os
import shutil
import subprocess
import sys
import tempfile
import unittest

import yaml

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, REPO)
import rule_paths  # noqa: E402

# ARCH-A-001 as it read before 70d23e4 (PR 77): it fixed /apps and /packages paths that
# IMPL-ARCH-RS-011 (/crates) contradicted.
OLD_ARCH_A_001 = (
    "Monorepo with collocated packages for a single product with one to three agents. "
    "Structure includes /apps/web (browser bundle), /apps/server (API server), /packages/core "
    "(business logic and domain types), /packages/ui (shared UI components), /packages/services "
    "(API clients and external adapters), /packages/integrations (third-party SDK wrappers), "
    "/tests (unit, integration, e2e), and /docs. All code shares a single version."
)


def copy_rules(tmp):
    shutil.copytree(os.path.join(REPO, "rules"), os.path.join(tmp, "rules"))


def set_description(tmp, rel, number, text):
    path = os.path.join(tmp, rel)
    with open(path) as fh:
        data = yaml.safe_load(fh)
    for rule in data["rules"]:
        if rule["number"] == number:
            rule["description"] = text
    with open(path, "w") as fh:
        yaml.safe_dump(data, fh)


class RulePathsTest(unittest.TestCase):
    def test_current_rules_have_no_path_conflict(self):
        self.assertEqual(rule_paths.find_conflicts(REPO), [])

    def test_defeat_run_pre_pr_77_arch_a_001_fails_naming_both_rules(self):
        with tempfile.TemporaryDirectory() as tmp:
            copy_rules(tmp)
            set_description(tmp, "rules/blueprints/arch.yaml", "ARCH-A-001", OLD_ARCH_A_001)
            found = rule_paths.find_conflicts(tmp)
            pairs = {(arch, impl) for arch, impl, _, _ in found}
            self.assertIn(("ARCH-A-001", "IMPL-ARCH-RS-011"), pairs)

    def test_validate_rules_fails_and_names_both_rules(self):
        with tempfile.TemporaryDirectory() as tmp:
            copy_rules(tmp)
            for name in ("validate_rules.py", "rule_paths.py", "retired_terms.py", "retired_terms.yaml"):
                shutil.copy(os.path.join(REPO, name), tmp)
            set_description(tmp, "rules/blueprints/arch.yaml", "ARCH-A-001", OLD_ARCH_A_001)
            run = subprocess.run([sys.executable, "validate_rules.py"], cwd=tmp, capture_output=True, text=True)
            self.assertNotEqual(run.returncode, 0)
            line = [l for l in run.stdout.splitlines() if "ARCH-A-001 against IMPL-ARCH-RS-011" in l]
            self.assertTrue(line, run.stdout)

    def test_matching_paths_pass(self):
        with tempfile.TemporaryDirectory() as tmp:
            os.makedirs(os.path.join(tmp, "rules", "blueprints"))
            os.makedirs(os.path.join(tmp, "rules", "implementations", "rs"))
            arch = {"number": "A-1", "hash": "aa", "type": "architecture", "description": "Fixes /crates and /tests.", "deprecated": False}
            impl = {"number": "I-1", "hash": "bb", "type": "implementation", "description": "Uses /crates/web and /tests/e2e.", "deprecated": False,
                    "links": [{"target": "aa", "rel": "implements"}]}
            with open(os.path.join(tmp, "rules", "blueprints", "a.yaml"), "w") as fh:
                yaml.safe_dump({"rules": [arch]}, fh)
            with open(os.path.join(tmp, "rules", "implementations", "rs", "i.yaml"), "w") as fh:
                yaml.safe_dump({"rules": [impl]}, fh)
            self.assertEqual(rule_paths.find_conflicts(tmp), [])

    def test_prose_slashes_are_not_paths(self):
        self.assertEqual(rule_paths.paths_in("Use and/or https://example.com/x or a/b."), set())
        self.assertEqual(rule_paths.paths_in("Lives in /crates/web. Example (non-normative): /apps/web"), {"/crates/web"})

    def test_deprecated_and_unlinked_rules_are_ignored(self):
        with tempfile.TemporaryDirectory() as tmp:
            os.makedirs(os.path.join(tmp, "rules", "blueprints"))
            os.makedirs(os.path.join(tmp, "rules", "implementations", "rs"))
            arch = {"number": "A-1", "hash": "aa", "type": "architecture", "description": "Fixes /apps/web.", "deprecated": False}
            impl = {"number": "I-1", "hash": "bb", "type": "implementation", "description": "Uses /crates/web.", "deprecated": False,
                    "links": [{"target": "aa", "rel": "implements"}]}
            other = {"number": "I-2", "hash": "cc", "type": "implementation", "description": "Uses /crates/web.", "deprecated": False,
                     "links": [{"target": "aa", "rel": "related"}]}
            with open(os.path.join(tmp, "rules", "blueprints", "a.yaml"), "w") as fh:
                yaml.safe_dump({"rules": [arch]}, fh)
            with open(os.path.join(tmp, "rules", "implementations", "rs", "i.yaml"), "w") as fh:
                yaml.safe_dump({"rules": [impl, other]}, fh)
            self.assertEqual([(a, i) for a, i, _, _ in rule_paths.find_conflicts(tmp)], [("A-1", "I-1")])
            impl["deprecated"] = True
            with open(os.path.join(tmp, "rules", "implementations", "rs", "i.yaml"), "w") as fh:
                yaml.safe_dump({"rules": [impl, other]}, fh)
            self.assertEqual(rule_paths.find_conflicts(tmp), [])


if __name__ == "__main__":
    unittest.main()
