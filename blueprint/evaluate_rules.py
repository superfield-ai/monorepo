#!/usr/bin/env python3
"""Deterministic evaluator: run the machine-checkable checks on a snapshot and report findings.

A snapshot is a directory. The first check, retired-terms, reads the snapshot's `rules/` tree.
Only checks with an unambiguous machine-checkable predicate are registered in CHECKS. Every rule
of the snapshot's catalog that no check covers is reported as "not evaluated", never as passed.
Every finding carries `deterministic: true`, so a later model finding can be told apart.

    python3 evaluate_rules.py SNAPSHOT [--json] [--verbose] [--terms FILE]

Exit status: 0 with no findings, 1 with findings, 2 on a bad snapshot.
"""
import argparse
import glob
import json
import os
import sys

import yaml

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import retired_terms  # noqa: E402

DETERMINISTIC = True
NOT_EVALUATED_REASON = "no machine-checkable predicate"


def check_retired_terms(snapshot, terms_file=None):
    """Retired terms in normative rule text. The rule reference is the policy entry that bans the term."""
    findings = []
    for d in retired_terms.find_violation_details(snapshot, terms_file):
        findings.append(
            {
                "rule_id": "retired-terms",
                "file": d["file"],
                "line": d["line"],
                "rule_ref": f"retired_terms.yaml#scopes/{d['scope']}",
                "subject": f"{d['rule']}.{d['field']}",
                "evidence": d["term"],
            }
        )
    return findings


# id -> {"run": function(snapshot, terms_file) -> findings, "covers": catalog rule numbers it decides}.
# A check that decides a catalog rule lists the rule's number in "covers". retired-terms is a
# hygiene check on rule text and decides no catalog rule.
CHECKS = {
    "retired-terms": {"run": check_retired_terms, "covers": []},
}


def catalog_rules(snapshot):
    """Return (number, file) for every rule in the snapshot's rules/ tree."""
    rules = []
    paths = glob.glob(os.path.join(snapshot, "rules", "blueprints", "*.yaml")) + glob.glob(
        os.path.join(snapshot, "rules", "implementations", "**", "*.yaml"), recursive=True
    )
    for path in sorted(paths):
        with open(path) as fh:
            data = yaml.safe_load(fh) or {}
        for rule in data.get("rules", []) or []:
            rules.append((str(rule.get("number", "?")), os.path.relpath(path, snapshot)))
    return rules


def evaluate(snapshot, terms_file=None):
    """Return {"findings": [...], "checks": [...], "not_evaluated": [...]} for the snapshot."""
    findings, checks, covered = [], [], set()
    for check_id in sorted(CHECKS):
        check = CHECKS[check_id]
        found = check["run"](snapshot, terms_file)
        for f in found:
            f["deterministic"] = DETERMINISTIC
            f["source"] = "deterministic"
        findings.extend(found)
        covered.update(check["covers"])
        checks.append({"id": check_id, "status": "evaluated", "findings": len(found)})
    findings.sort(key=lambda f: (f["file"], f["line"], f["rule_id"], f["subject"], f["evidence"]))
    not_evaluated = [
        {"rule": number, "file": rel, "status": "not evaluated", "reason": NOT_EVALUATED_REASON}
        for number, rel in catalog_rules(snapshot)
        if number not in covered
    ]
    return {"findings": findings, "checks": checks, "not_evaluated": not_evaluated}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("snapshot", help="snapshot directory")
    parser.add_argument("--json", action="store_true", help="print the full result as JSON")
    parser.add_argument("--verbose", action="store_true", help="list every rule that was not evaluated")
    parser.add_argument("--terms", help="retired terms file (default: retired_terms.yaml beside this script)")
    args = parser.parse_args(argv)
    if not os.path.isdir(args.snapshot):
        print(f"evaluate_rules: {args.snapshot} is not a directory", file=sys.stderr)
        return 2
    result = evaluate(args.snapshot, args.terms)
    if args.json:
        json.dump(result, sys.stdout, indent=2, sort_keys=True)
        print()
    else:
        for f in result["findings"]:
            print(
                f"[deterministic] {f['rule_id']} {f['file']}:{f['line']} {f['rule_ref']} "
                f"{f['subject']} names {f['evidence']}"
            )
        for c in result["checks"]:
            print(f"check {c['id']}: evaluated, {c['findings']} findings")
        ne = result["not_evaluated"]
        print(f"not evaluated: {len(ne)} rules ({NOT_EVALUATED_REASON})")
        if args.verbose:
            for r in ne:
                print(f"not evaluated: {r['rule']} {r['file']}")
    return 1 if result["findings"] else 0


if __name__ == "__main__":
    sys.exit(main())
