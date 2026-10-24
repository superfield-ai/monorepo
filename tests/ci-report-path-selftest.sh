#!/usr/bin/env bash
# tests/ci-report-path-selftest.sh — the CI report is written where flowd can copy it back from (feature
# ci-report-path-outside-private-clone).
#
# Since flowd's private clone (run-ci-private-clone), a CI step runs in a clone of the commit. FORGECTL_CI_REPORT still names a
# path under the live worktree, a directory the container does not have, so a plain open() raised FileNotFoundError and every full
# run failed at the blueprint gate. The report writers (ci/write-test-report.py, blueprint/ci/report.py) now write the same file
# name at the top of the checkout when the named directory is missing; flowd copies it back from there.
#
# Cases, for each writer:
#   missing — the directory does not exist: the file lands at the checkout top, from a subdirectory too;
#   present — the directory exists: the file lands at the path given;
#   defeat  — a copy of the writer with a plain open() fails the missing case.
#
# Needs python3 on PATH. Reads files only otherwise.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

fail() {
  echo "ci-report-path-selftest: FAIL: $*" >&2
  exit 1
}

# $1 = writer script, $2 = target a copy of it should write when the directory is missing (basename only)
probe() {
  python3 -I - "$1" "$2" "$3" <<'PY'
import importlib.util, os, sys, tempfile
script, mode, workdir = sys.argv[1], sys.argv[2], sys.argv[3]
spec = importlib.util.spec_from_file_location("writer", script)
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
os.makedirs(os.path.join(workdir, ".git"), exist_ok=True)
sub = os.path.join(workdir, "blueprint", "ci")
os.makedirs(sub, exist_ok=True)
os.chdir(sub)
if mode == "missing":
    got = mod.report_target("/nonexistent-live-worktree/.forgectl-ci-report-1-0.json")
    want = os.path.join(workdir, ".forgectl-ci-report-1-0.json")
else:
    present = os.path.join(workdir, "live")
    os.makedirs(present, exist_ok=True)
    given = os.path.join(present, ".forgectl-ci-report-2-0.json")
    got, want = mod.report_target(given), given
if os.path.realpath(got) != os.path.realpath(want):
    print(f"{mode}: got {got}, want {want}", file=sys.stderr)
    sys.exit(1)
PY
}

for writer in ci/write-test-report.py blueprint/ci/report.py; do
  probe "$writer" missing "$TMP/a" || fail "$writer: missing directory does not fall back to the checkout top"
  probe "$writer" present "$TMP/b" || fail "$writer: an existing directory is not used as given"
  # defeat: a plain open() has no report_target, so the probe cannot even load the fallback
  sed 's/^def report_target(path):/def report_target_disabled(path):/' "$writer" >"$TMP/defeated.py"
  if probe "$TMP/defeated.py" missing "$TMP/c" 2>/dev/null; then
    fail "$writer: the defeated copy still passed the missing case"
  fi
  echo "ok: $writer writes at the checkout top when the live directory is missing"
done
echo "ci-report-path-selftest: PASS"
