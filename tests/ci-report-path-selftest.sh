#!/usr/bin/env bash
# tests/ci-report-path-selftest.sh — the CI report is written where flowd can copy it back from (feature
# ci-report-path-outside-private-clone).
#
# Since flowd's private clone (run-ci-private-clone), a CI step runs in a clone of the commit. FORGECTL_CI_REPORT still names a
# path under the live worktree, a directory the container does not have, so a plain open() raised FileNotFoundError and every full
# run failed at the blueprint gate. The report writers (ci/write-test-report.py, blueprint/ci/report.ts) now write the same file
# name at the top of the checkout when the named directory is missing; flowd copies it back from there.
#
# Cases, for each writer:
#   missing — the directory does not exist: the file lands at the checkout top, from a subdirectory too;
#   present — the directory exists: the file lands at the path given;
#   defeat  — a copy of the writer with a plain open() fails the missing case.
#
# Needs python3 and bun on PATH. Reads files only otherwise. blueprint/ci/report.ts was report.py until
# blueprint-tooling-to-bun-typescript, and imports `yaml` from blueprint/node_modules or NODE_PATH.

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

for writer in ci/write-test-report.py; do
  probe "$writer" missing "$TMP/a" || fail "$writer: missing directory does not fall back to the checkout top"
  probe "$writer" present "$TMP/b" || fail "$writer: an existing directory is not used as given"
  # defeat: a plain open() has no report_target, so the probe cannot even load the fallback
  sed 's/^def report_target(path):/def report_target_disabled(path):/' "$writer" >"$TMP/defeated.py"
  if probe "$TMP/defeated.py" missing "$TMP/c" 2>/dev/null; then
    fail "$writer: the defeated copy still passed the missing case"
  fi
  echo "ok: $writer writes at the checkout top when the live directory is missing"
done

# The bun writer. $1 = a copy of blueprint/ (holding ci/report.ts and tooling/), $2 = mode, $3 = workdir.
probe_bun() {
  mkdir -p "$3/.git" "$3/blueprint/ci"
  (cd "$3/blueprint/ci" && NODE_PATH="$ROOT/blueprint/node_modules${NODE_PATH:+:$NODE_PATH}" \
    bun --no-install -e '
      const { reportTarget } = await import(process.argv[1] + "/ci/report.ts");
      const [mode, workdir] = [process.argv[2], process.argv[3]];
      const fs = await import("node:fs");
      const path = await import("node:path");
      const real = (p) => path.join(fs.realpathSync(path.dirname(p)), path.basename(p));
      let got, want;
      if (mode === "missing") {
        got = reportTarget("/nonexistent-live-worktree/.forgectl-ci-report-1-0.json");
        want = workdir + "/.forgectl-ci-report-1-0.json";
      } else {
        fs.mkdirSync(workdir + "/live", { recursive: true });
        want = workdir + "/live/.forgectl-ci-report-2-0.json";
        got = reportTarget(want);
      }
      if (real(got) !== real(want)) {
        console.error(`${mode}: got ${got}, want ${want}`);
        process.exit(1);
      }' "$1" "$2" "$3")
}

writer=blueprint/ci/report.ts
mkdir -p "$TMP/bp/ci"
cp -r blueprint/tooling "$TMP/bp/tooling"
cp "$writer" "$TMP/bp/ci/report.ts"
probe_bun "$TMP/bp" missing "$TMP/d" || fail "$writer: missing directory does not fall back to the checkout top"
probe_bun "$TMP/bp" present "$TMP/e" || fail "$writer: an existing directory is not used as given"
# defeat: a copy whose reportTarget returns the path unchanged, as a plain open() would use it
sed 's/^export function reportTarget(p: string): string {$/&\n  return p;/' "$writer" >"$TMP/bp/ci/report.ts"
grep -q '^  return p;$' "$TMP/bp/ci/report.ts" || fail "$writer: the defeat edit did not apply"
if probe_bun "$TMP/bp" missing "$TMP/f" 2>/dev/null; then
  fail "$writer: the defeated copy still passed the missing case"
fi
echo "ok: $writer writes at the checkout top when the live directory is missing"
echo "ci-report-path-selftest: PASS"
