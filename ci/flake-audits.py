#!/usr/bin/env python3
"""The open flake audits of this CI run: the banner, the provisional skips, and the expiry gate.

`ci-flake-audit-and-recheck-log` (chapter 8 of docs/technical/agentic-development/08-failures-and-recovery.md).
A flake audit lives in the plan store, never in this tree. `forgectl run-ci` hands the CI command every open
audit as one line of JSON in FORGECTL_FLAKE_AUDITS (`forge_core::flake_audit::ci_env_value`): id, test, libtest
name, package, owning feature, state, opened date, age in days, expiry, recheck-log length, and `skip`, true
only for an audit graded flaky whose skip is in force and that is not this run's own repair.

  flake-audits.py --banner     the banner every CI run prints: each open audit with its age, owner, expiry and
                               recheck-log length, and which tests this run skips. Never fails on an expiry.
  flake-audits.py --skip-args  one "--skip <libtest name>" pair per line, for `cargo test -- --exact`
  flake-audits.py --json       the report entries, {"test", "reason", "class": "flaky"}, for the report's
                               `skipped` key: only tests whose package this run selected
  flake-audits.py --gate       exit 1 naming each open audit past its expiry. The gate fails the day after.

FLAKE_AUDIT_TODAY (YYYY-MM-DD) stands in for today's UTC date in the selftest. A value that is not the JSON forgectl
writes fails every mode, by name: a malformed hand-off must not read as "no audit".
"""

import datetime
import json
import os
import sys

ENV = "FORGECTL_FLAKE_AUDITS"


def audits():
    raw = os.environ.get(ENV)
    if raw is None or raw.strip() == "":
        return None
    try:
        rows = json.loads(raw)
        assert isinstance(rows, list)
        for r in rows:
            for key in ("id", "test", "libtest", "package", "owner", "state", "expires", "recheck_log", "skip"):
                assert key in r, key
    except (ValueError, AssertionError) as exc:
        print(f"flake audits: {ENV} is not the JSON forgectl writes ({exc!r}); refusing to guess", file=sys.stderr)
        sys.exit(2)
    return rows


def today():
    return os.environ.get("FLAKE_AUDIT_TODAY") or datetime.datetime.now(datetime.timezone.utc).date().isoformat()


def expired(row):
    return today() > row["expires"]


def selected_packages():
    """The packages this run selected, or None when it recorded no selection (every package assumed)."""
    path = os.environ.get("CI_SELECTION_RECORD")
    if not path or not os.path.exists(path):
        return None
    with open(path, encoding="utf-8") as fh:
        record = json.load(fh)
    if record.get("mode") == "all":
        return None
    return {p["name"] for p in record.get("packages", []) if p.get("selected")}


def line(row):
    return (
        f"flake audit {row['id']}: {row['test']} [{row['state']}] age {row.get('age_days', 0)}d, owner {row['owner']}, "
        f"expires {row['expires']}{' (EXPIRED)' if expired(row) else ''}, recheck log {row['recheck_log']}"
        f"{' -- SKIPPED in this run, coverage reduced' if row['skip'] else ''}"
    )


def banner(rows):
    if rows is None:
        print(f"flake audits: none open ({ENV} not set by forgectl)")
        return 0
    skipped = sum(1 for r in rows if r["skip"])
    print(f"flake audits: {len(rows)} open, {skipped} provisional skip(s) in force (reduced coverage)")
    for r in rows:
        print("  " + line(r))
    return 0


def reason(row):
    return (
        f"flaky: provisional skip under flake audit {row['id']}, owned by {row['owner']}, expires {row['expires']}, "
        f"recheck log {row['recheck_log']}"
    )


def main():
    mode = sys.argv[1] if len(sys.argv) == 2 else ""
    rows = audits()
    if mode == "--banner":
        return banner(rows)
    skips = [r for r in rows or [] if r["skip"]]
    if mode == "--skip-args":
        for r in skips:
            print("--skip")
            print(r["libtest"])
        return 0
    if mode == "--json":
        selected = selected_packages()
        entries = [
            {"test": r["test"], "reason": reason(r), "class": "flaky"}
            for r in skips
            if selected is None or r["package"] in selected
        ]
        print(json.dumps(entries))
        return 0
    if mode == "--gate":
        late = [r for r in rows or [] if expired(r)]
        for r in skips:
            print(f"skipped: {r['test']} ({reason(r)})")
        if late:
            print(f"{len(late)} flake audit(s) past their expiry; renew each with a fresh grading receipt "
                  "(forgectl flake-audit renew) or retire the test (forgectl flake-audit retire):", file=sys.stderr)
            for r in late:
                print("  " + line(r), file=sys.stderr)
            return 1
        return 0
    print(__doc__, file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main())
