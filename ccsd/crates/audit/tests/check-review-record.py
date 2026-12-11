#!/usr/bin/env python3
"""check-review-record.py: checks a ccsd security review record (feature ccsd-human-security-review-optional).

Contract, for the record named on the command line:
  1. It names its tier and its reviewer. An `ai-agent-review` record names the reviewer as an AI agent with a model.
  2. The reviewed commit (the first `Commit reviewed:` sha) resolves in git and is an ancestor of HEAD.
  3. Every row of the Findings table has a closer: a commit sha that resolves in git, or a plan feature id in
     backticks (`ccsd-...`). With FORGECTL_CHECK=1 each feature id must also exist in `forgectl show-feature`.
  4. It has a `## Human sign-off` section. The section says `None.` or holds a line that names a human, a date and a
     commit. A record that claims a human reviewer must carry such a line.

Run:      python3 ccsd/crates/audit/tests/check-review-record.py ccsd/docs/code-reviews/2026-12-11-m5-ai-agent-security-review.md
Selftest: python3 ccsd/crates/audit/tests/check-review-record.py --selftest (the defeat runs: a finding with no closer, and a
          human reviewer with no sign-off line, each fail)
--no-git skips resolving shas in git (the CI image test, ccsd/crates/audit/tests/review_record.rs): a closer must
still be a sha or a feature id. Exits 0 when every check passes, 1 otherwise.
"""

import os
import re
import subprocess
import sys

SHA = re.compile(r"`([0-9a-f]{9,40})`")
FEATURE = re.compile(r"`(ccsd-[a-z0-9-]+)`")
SIGNOFF = re.compile(r"^- \*\*Signed:\*\* .+, \d{1,2} \w+ \d{4}, commit `[0-9a-f]{9,40}`", re.M)


def sha_ok(sha):
    r = subprocess.run(["git", "cat-file", "-e", sha + "^{commit}"], capture_output=True)
    return r.returncode == 0


def feature_ok(fid):
    if os.environ.get("FORGECTL_CHECK") != "1":
        return True
    r = subprocess.run(["forgectl", "show-feature", fid], capture_output=True, text=True)
    return r.returncode == 0 and f"Feature: {fid}" in r.stdout


def section(text, title):
    m = re.search(rf"^## {re.escape(title)}\n(.*?)(?=^## |\Z)", text, re.S | re.M)
    return m.group(1) if m else None


def check(text, resolve=True):
    errs = []
    if "**Tier:** `ai-agent-review`" in text:
        if not re.search(r"\*\*Who reviewed\.\*\* An AI agent", text) or "model `" not in text:
            errs.append("an ai-agent-review record must name the reviewer as an AI agent and its model")
    elif "**Tier:**" not in text:
        errs.append("no tier")
    m = re.search(r"\*\*Commit reviewed:\*\* `([0-9a-f]{9,40})`", text)
    if not m:
        errs.append("no reviewed commit")
    elif resolve:
        if not sha_ok(m.group(1)):
            errs.append(f"reviewed commit {m.group(1)} does not resolve")
        elif subprocess.run(["git", "merge-base", "--is-ancestor", m.group(1), "HEAD"]).returncode != 0:
            errs.append(f"reviewed commit {m.group(1)} is not on this history")
    findings = section(text, "Findings")
    rows = [] if findings is None else [l for l in findings.splitlines() if re.match(r"^\| [A-Z]\d+ ", l)]
    if not rows:
        errs.append("no findings table rows")
    for row in rows:
        fid = row.split("|")[1].strip()
        closer = row.rstrip().rstrip("|").split("|")[-1]
        shas = [s for s in SHA.findall(closer) if not resolve or sha_ok(s)]
        feats = [f for f in FEATURE.findall(closer) if not resolve or feature_ok(f)]
        if not shas and not feats:
            errs.append(f"finding {fid} has no closing commit or plan feature")
    signoff = section(text, "Human sign-off")
    if signoff is None:
        errs.append("no Human sign-off section")
    else:
        signed = SIGNOFF.search(signoff)
        if not signed and not signoff.strip().startswith("None."):
            errs.append("the Human sign-off section is neither None. nor a signed line")
        claims_human = re.search(r"\*\*Who reviewed\.\*\* (A|The) human", text)
        if claims_human and not signed:
            errs.append("the record names a human reviewer with no sign-off line")
    return errs


def selftest():
    path = os.path.join(os.path.dirname(__file__), "..", "..", "..", "docs", "code-reviews",
                        "2026-12-11-m5-ai-agent-security-review.md")
    good = open(path).read()
    fails = 0
    if check(good, resolve=False):
        print("selftest: the real record should pass:", check(good, resolve=False))
        fails += 1
    no_closer = re.sub(r"(\| C2 \|.*\| )Filed: `[^`]+`( \|)", r"\1Open\2", good)
    if no_closer == good or not any("C2" in e for e in check(no_closer, resolve=False)):
        print("selftest: a finding with no closer was not caught")
        fails += 1
    human = good.replace("**Who reviewed.** An AI agent", "**Who reviewed.** A human")
    if not any("human reviewer" in e for e in check(human, resolve=False)):
        print("selftest: a human reviewer with no sign-off line was not caught")
        fails += 1
    print("selftest:", "FAIL" if fails else "PASS (both defeat runs caught)")
    return 1 if fails else 0


def main():
    if sys.argv[1:] == ["--selftest"]:
        return selftest()
    args = sys.argv[1:]
    resolve = True
    if args[:1] == ["--no-git"]:
        resolve, args = False, args[1:]
    if len(args) != 1:
        print(__doc__)
        return 2
    sys.argv[1:] = args
    errs = check(open(sys.argv[1]).read(), resolve=resolve)
    for e in errs:
        print("FAIL:", e)
    print("FAIL" if errs else "PASS", sys.argv[1])
    return 1 if errs else 0


if __name__ == "__main__":
    sys.exit(main())
