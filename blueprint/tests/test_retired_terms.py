"""Tests for the retired terms check."""
import os
import shutil
import subprocess
import sys
import tempfile
import unittest

import yaml

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, REPO)
import retired_terms  # noqa: E402

# The commit just before tier 1 of the blueprint capability rewrite (PRs 71 to 76).
BEFORE_TIER_1 = "b7774f5"


def export_commit(commit, dest):
    # BEFORE_TIER_1 predates Blueprint's import into the monorepo at blueprint/, so its rules/ sits
    # at the root of its tree. git archive run from a subdirectory archives only that subdirectory
    # and reads a pathspec relative to it, so it runs from the top level of the repository.
    toplevel = subprocess.run(
        ["git", "rev-parse", "--show-toplevel"], cwd=REPO, capture_output=True, text=True, check=True
    ).stdout.strip()
    archive = subprocess.run(["git", "archive", commit, "rules"], cwd=toplevel, capture_output=True)
    if archive.returncode != 0:
        return False
    subprocess.run(["tar", "-x", "-C", dest], input=archive.stdout, check=True)
    return True


class RetiredTermsTest(unittest.TestCase):
    def test_current_rules_have_no_retired_terms(self):
        self.assertEqual(retired_terms.find_violations(REPO), [])

    def test_rules_before_tier_1_fail(self):
        with tempfile.TemporaryDirectory() as tmp:
            if not export_commit(BEFORE_TIER_1, tmp):
                self.skipTest(f"{BEFORE_TIER_1} is not in this clone")
            found = retired_terms.find_violations(tmp, os.path.join(REPO, "retired_terms.yaml"))
            terms = {t.lower() for _, _, _, t in found}
            self.assertTrue({"leptos", "axum", "tailwind", "trunk", "sqlx", "testcontainers"} <= terms, terms)

    def test_defeat_run_reintroduced_term_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            shutil.copytree(os.path.join(REPO, "rules"), os.path.join(tmp, "rules"))
            path = os.path.join(tmp, "rules", "implementations", "rs", "arch-rs.yaml")
            with open(path) as fh:
                data = yaml.safe_load(fh)
            data["rules"][0]["description"] += " Leptos is the UI framework."
            with open(path, "w") as fh:
                yaml.safe_dump(data, fh)
            found = retired_terms.find_violations(tmp, os.path.join(REPO, "retired_terms.yaml"))
            self.assertIn(("rules/implementations/rs/arch-rs.yaml", data["rules"][0]["number"], "description", "Leptos"), found)

    def test_defeat_run_github_actions_and_ruleset_fail(self):
        with tempfile.TemporaryDirectory() as tmp:
            shutil.copytree(os.path.join(REPO, "rules"), os.path.join(tmp, "rules"))
            path = os.path.join(tmp, "rules", "blueprints", "process.yaml")
            with open(path) as fh:
                data = yaml.safe_load(fh)
            data["rules"][0]["description"] += " A GitHub Actions workflow applies the ruleset."
            with open(path, "w") as fh:
                yaml.safe_dump(data, fh)
            found = retired_terms.find_violations(tmp, os.path.join(REPO, "retired_terms.yaml"))
            terms = {t.lower() for rel, _, _, t in found if rel == "rules/blueprints/process.yaml"}
            self.assertEqual(terms, {"github actions", "ruleset"})

    def test_non_normative_example_and_deprecated_rules_are_allowed(self):
        with tempfile.TemporaryDirectory() as tmp:
            os.makedirs(os.path.join(tmp, "rules", "implementations", "rs"))
            os.makedirs(os.path.join(tmp, "rules", "blueprints"))
            rules = [
                {"number": "X-1", "name": "a", "description": "Use a driver. Example (non-normative): sqlx.", "deprecated": False},
                {"number": "X-2", "name": "b", "description": "Axum is the server.", "deprecated": True},
            ]
            with open(os.path.join(tmp, "rules", "implementations", "rs", "t.yaml"), "w") as fh:
                yaml.safe_dump({"rules": rules}, fh)
            self.assertEqual(retired_terms.find_violations(tmp, os.path.join(REPO, "retired_terms.yaml")), [])


if __name__ == "__main__":
    unittest.main()
