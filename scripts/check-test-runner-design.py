#!/usr/bin/env python3
"""Hold the test runner design and the replay table it rests on together (symbol-aware-test-runner-design).

    python3 scripts/check-test-runner-design.py                 the committed documents
    python3 scripts/check-test-runner-design.py --docs DIR      test-runner-design.md and symbol-replay.md in DIR

The design, docs/technical/test-runner-design.md:
  - every section of SECTIONS is there and holds text
  - the ownership table names every feature of FEATURES with what the design takes from it
  - the unknown-inputs table has a row for every input of INPUTS. Each decision is `run` or `reuse`, and a `reuse` row
    names the declared input that justifies it
  - the options table gives every option of OPTIONS a verdict and a reason
  - the CI result reuse section says that a run narrowed by test name is no evidence
  - every slice of the build plan has an acceptance criterion and one `Defeat run:` line
  - the Replay result section quotes the fallback rate of the table

The table, docs/technical/symbol-replay.md:
  - it has one row for each of the 100 newest first-parent merges up to its end sha that change a .rs file, as
    `git log` gives them, newest first
  - every row is whole
  - the summary and the reasons are what the rows add up to

The strategy links the design from "Symbol-level merge runs". It reads files and git history only.
Exit 0 when everything holds, 1 with one line per finding.
"""

import argparse
import collections
import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
MERGES = 100
SECTIONS = ("Status", "What exists and who owns it", "Local command", "CI result reuse", "Artifact sharing",
            "Unknown inputs", "Options", "Replay result", "Build plan")
FEATURES = ("ci-merge-runs-select-by-package-graph", "ci-merge-runs-select-by-symbol-graph",
            "ci-tree-proofs-failed-only-reruns-and-closure-selection", "ci-run-ledger-and-waste-report",
            "gate-packages-runs-nextest", "build-output-owned-by-worktree", "host-builds-use-kache")
INPUTS = ("Database", "Container", "Spawned binary", "Fixture or embedded file", "Non-Rust file",
          "Environment variable", "Network", "Proc macro", "build.rs", "cfg or feature change", "Uncommitted edit",
          "New test", "Doctest", "rust-analyzer failure")
OPTIONS = ("Package closure", "Symbol graph", "Coverage-based selection", "Input-keyed result caching")
VERDICTS = ("adopt", "reject", "later")
NO_EVIDENCE = "A run narrowed by test name writes no proof and counts as no evidence."
EMPTY = ("", "-", "none", "n/a", "todo", "tbd")
ROW_HEADER = ["Merge", "Catch-up", "Level two", "Outcome", "Tests", "Seconds", "Cause", "Reason"]

findings = []


def bad(text):
    findings.append(text)


def sections(text, level):
    """{heading: body} for the headings of one level. A deeper heading stays in the body."""
    out, name, fence = collections.OrderedDict(), None, False
    for line in text.splitlines():
        if line.startswith("```"):
            fence = not fence
        m = None if fence else re.match(r"(#+) (.+?)\s*$", line)
        if m and len(m.group(1)) == level:
            name = m.group(2)
            if name in out:
                bad(f"the heading '{name}' is there twice")
            out[name] = []
        elif m and len(m.group(1)) < level:
            name = None
        elif name is not None:
            out[name].append(line)
    return {k: "\n".join(v).strip() for k, v in out.items()}


def table(text, first):
    """The rows of the table whose first header cell is `first`, as lists of cells, with the header first."""
    rows = []
    for line in text.splitlines():
        if not line.startswith("|"):
            if rows:
                break
            continue
        cells = [c.strip() for c in line.strip().strip("|").split("|")]
        if rows or cells[0] == first:
            rows.append(cells)
    if any(len(r) != len(rows[0]) for r in rows):
        bad(f"the table '{first}' has a row with another number of cells")
        return []
    return [rows[0]] + rows[2:] if len(rows) > 2 else []


def keyed(name, rows, wanted):
    """{first cell: {header: cell}}, with a finding for a wanted key that is missing, repeated or not known."""
    out = {}
    for r in rows[1:]:
        key = r[0].strip("`")
        if key in out:
            bad(f"{name}: '{key}' has two rows")
        if key not in wanted:
            bad(f"{name}: '{key}' is not a row this table should have")
        out[key] = dict(zip(rows[0], r))
    for key in wanted:
        if key not in out:
            bad(f"{name}: no row for '{key}'")
    return out


def check_design(text):
    parts = sections(text, 2)
    for name in SECTIONS:
        if not parts.get(name):
            bad(f"the design has no section '{name}', or it is empty")
    get = lambda name: parts.get(name, "")
    if "proposal" not in get("Status"):
        bad("the Status section does not say that the design is a proposal")
    owners = keyed("ownership table", table(get("What exists and who owns it"), "Feature or request"), FEATURES)
    for key, row in owners.items():
        if row.get("What the design takes from it", "").lower() in EMPTY:
            bad(f"ownership table: '{key}' does not say what the design takes from it")
    inputs = keyed("unknown-inputs table", table(get("Unknown inputs"), "Input"), INPUTS)
    for key, row in inputs.items():
        decision, declared = row.get("Decision", ""), row.get("Declared input", "")
        if decision not in ("run", "reuse"):
            bad(f"unknown-inputs table: the decision for '{key}' is '{decision}', not run or reuse")
        if decision == "reuse" and declared.lower() in EMPTY:
            bad(f"unknown-inputs table: '{key}' is reused and names no declared input")
    options = keyed("options table", table(get("Options"), "Option"), OPTIONS)
    for key, row in options.items():
        if row.get("Verdict") not in VERDICTS:
            bad(f"options table: the verdict for '{key}' is '{row.get('Verdict')}', not one of {', '.join(VERDICTS)}")
        if row.get("Reason", "").lower() in EMPTY:
            bad(f"options table: '{key}' has no reason")
    if NO_EVIDENCE not in " ".join(get("CI result reuse").split()):
        bad(f"the CI result reuse section does not say: {NO_EVIDENCE}")
    slices = sections(get("Build plan"), 3)
    if not slices:
        bad("the build plan has no slice")
    for name, body in slices.items():
        after = body.partition("Acceptance criteria:")[2]
        if not re.match(r"\s*\n- \S", after):
            bad(f"build plan: '{name}' has no acceptance criterion")
        defeats = len(re.findall(r"^Defeat run: \S", body, re.M))
        if defeats != 1:
            bad(f"build plan: '{name}' has {defeats} 'Defeat run:' lines, not one")
    return get("Replay result")


def merges(end):
    """[(sha, subject)] of the newest first-parent merges up to `end` that change a .rs file."""
    git = subprocess.Popen(["git", "-C", ROOT, "log", "--first-parent", "--merges", "--diff-merges=first-parent",
                            "--no-renames", "--name-only", "--format=%x01%H %s", end],
                           stdout=subprocess.PIPE, text=True, errors="replace")
    out, now = [], None
    for line in git.stdout:
        line = line.rstrip("\n")
        if line.startswith("\x01"):
            if len(out) == MERGES:
                break
            now = tuple(line[1:].split(" ", 1))
        # git quotes a path with special characters, so the suffix may be followed by a quote.
        elif now and re.search(r'\.rs"?$', line) and (not out or out[-1] != now):
            out.append(now)
    git.kill()
    git.wait()
    return out


def rate(part, whole):
    return f"{100 * part / whole:.1f}%" if whole else "none"


def check_replay(text):
    """Check the table. Returns the fallback rate its rows give."""
    parts = sections(text, 2)
    end = re.search(r"^- End sha: `([0-9a-f]{40})`$", parts.get("Run", ""), re.M)
    if not end:
        bad("the replay records no end sha")
        return None
    end = end.group(1)
    if subprocess.run(["git", "-C", ROOT, "merge-base", "--is-ancestor", end, "HEAD"], capture_output=True).returncode:
        bad(f"the end sha {end} is not in the history of HEAD")
        return None
    rows = table(parts.get("Merges", ""), "Merge")
    if not rows or rows[0] != ROW_HEADER:
        bad(f"the replay's rows do not have the columns {', '.join(ROW_HEADER)}")
        return None
    rows = [dict(zip(ROW_HEADER, r)) for r in rows[1:]]
    subjects = dict(merges(end))
    want, have = list(subjects), [r["Merge"].strip("`") for r in rows]
    for sha in want:
        if have.count(sha) != 1:
            bad(f"the replay has {have.count(sha)} rows for the merge {sha}, not one")
    for sha in have:
        if sha not in subjects:
            bad(f"the replay has a row for {sha}, which is not one of the {MERGES} newest merges with a .rs file")
    if len(want) != MERGES:
        bad(f"git gives {len(want)} merges, not {MERGES}")
    if sorted(want) == sorted(have) and want != have:
        bad("the replay's rows are not newest first")
    for r in rows:
        sha, narrowed = r["Merge"].strip("`"), r["Outcome"] == "narrowed"
        if r["Outcome"] not in ("narrowed", "fallback", "error"):
            bad(f"{sha}: the outcome is '{r['Outcome']}'")
        if not re.fullmatch(r"all|unknown|\d+ of \d+", r["Level two"]) or \
                (r["Level two"] == "unknown" and r["Outcome"] != "error"):
            bad(f"{sha}: the level-two answer is '{r['Level two']}'")
        if not re.fullmatch(r"\d+( \+ doctests)?" if narrowed else r"package set", r["Tests"]):
            bad(f"{sha}: the test count is '{r['Tests']}'")
        if not re.fullmatch(r"\d+\.\d", r["Seconds"]):
            bad(f"{sha}: the time is '{r['Seconds']}'")
        if narrowed != (r["Reason"] == "none") or narrowed != (r["Cause"] == "none") or not r["Reason"].strip("` "):
            bad(f"{sha}: a merge that is not narrowed needs a cause and a reason, and a narrowed one has none")
        if sha in subjects and (r["Catch-up"] == "yes") != bool(re.match(r"[Mm]erge (main\b|branch 'main')", subjects[sha])):
            bad(f"{sha}: the catch-up mark does not fit its subject")
    n = collections.Counter(r["Outcome"] for r in rows)
    own = [r for r in rows if r["Catch-up"] == "no"]
    result = rate(n["fallback"], len(rows))
    expected = {"Merges": str(len(rows)), "Narrowed": str(n["narrowed"]), "Fallback": str(n["fallback"]),
                "Error": str(n["error"]), "Fallback rate": result, "Catch-up merges": str(len(rows) - len(own)),
                "Fallback rate without catch-up merges": rate(sum(r["Outcome"] == "fallback" for r in own), len(own))}
    said = {r[0]: r[1] for r in table(parts.get("Summary", ""), "Measure")[1:]}
    for key in {**expected, **said}:
        if expected.get(key) != said.get(key):
            bad(f"the summary says {key} = {said.get(key)}, and the rows give {expected.get(key)}")
    causes = collections.Counter((r["Outcome"], r["Cause"]) for r in rows if r["Outcome"] != "narrowed")
    causes = {k: str(v) for k, v in causes.items()} or {("none", "none"): "0"}
    said = {(r[0], r[1]): r[2] for r in table(parts.get("Reasons", ""), "Outcome")[1:]}
    for key in {**causes, **said}:
        if causes.get(key) != said.get(key):
            bad(f"the reasons say {said.get(key)} for {' / '.join(key)}, and the rows give {causes.get(key)}")
    return result


def read(path):
    try:
        with open(path, encoding="utf-8") as f:
            return f.read()
    except OSError:
        bad(f"no file at {path}")
        return ""


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--docs", default=os.path.join(ROOT, "docs", "technical"))
    docs = ap.parse_args().docs
    quoted = check_design(read(os.path.join(docs, "test-runner-design.md")))
    result = check_replay(read(os.path.join(docs, "symbol-replay.md")))
    rates = re.findall(r"\bfallback rate (?:is|was) \**([\d.]+%)", " ".join(quoted.split()), re.I)
    if result and (not rates or rates[0] != result):
        bad(f"the Replay result section quotes the fallback rate {rates[0] if rates else 'nowhere'}, and the table gives {result}")
    strategy = sections(read(os.path.join(ROOT, "docs", "engineering-strategy.md")), 3)
    if strategy.get("Symbol-level merge runs", "").count("](technical/test-runner-design.md)") != 1:
        bad("docs/engineering-strategy.md does not link the design once from 'Symbol-level merge runs'")
    for text in findings:
        print(f"FAIL  {text}")
    if findings:
        sys.exit(1)
    print(f"test runner design: ok ({MERGES} merges, fallback rate {result})")


if __name__ == "__main__":
    main()
