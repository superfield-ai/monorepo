#!/usr/bin/env bash
# check-coverage-truth.sh — executed-coverage truth-table validator (issue #759).
#
# PURPOSE
#   Validate coverage-truth.toml against reality so a green CI check can never
#   masquerade as "tested". A green check only proves a unit *compiled*; this
#   validator asserts the manifest's recorded compiled / migrated / EXECUTED
#   inventory matches what the forgectl CI gates actually do.
#
# WHERE REALITY COMES FROM
#   forgectl CI through flowd is the only CI (owner rule 14 October 2026). The
#   GitHub Actions workflows this check used to parse are retired
#   (monorepo-remove-gh-actions). Reality is now read from scripts/ci-gates.sh,
#   the package selector it sources, and the test harness of each crate it runs.
#   Comment lines are ignored, so a note that names a command never counts as
#   running it.
#
# WHAT IT ENFORCES (exit non-zero on any divergence)
#   1. Manifest parses as valid TOML and has [meta] with schema_version (int)
#      and generated_by (string).
#   2. Exactly one [[unit]] row per directory under crates/* and packages/* —
#      no missing rows, no stale rows for paths that no longer exist.
#   3. Every row has required fields with correct types; path is unique and on
#      disk; kind matches path[0] ("crate" | "package").
#   4. Reality cross-checks:
#        - compiled_in_ci: every crate is true iff the gates run
#          `cargo check --workspace --all-targets` or `cargo clippy --workspace
#          --all-targets`. Clippy type-checks the same targets, so the gates
#          dropped the separate check (monorepo-ci-under-10-min).
#        - migrated_in_ci: true iff a gate script applies that unit's seed or
#          migrations (a `crates/<unit>/seed/` or `.../migrations/` path), or
#          the gates run the crate's tests and its test harness,
#          `crates/<unit>/src/testdb.rs`, applies its seed (`seed_sql()`).
#        - tests_executed_in_ci truthiness: a crate is >0 iff the gates run its
#          tests: a `cargo test ... -p <crate>` line, or the `ci` package
#          selector naming `os.path.join("crates", "<crate>")`. The selector
#          lives in ci/select-packages.sh, read when the gates source it. Every other
#          crate is 0. Packages are >0 iff they have *.test.ts under tests/unit
#          or tests/integration.
#
# CANONICAL DOCS
#   docs/engineering-strategy.md, "What CI evidence covers".
#   Schema: header comment of coverage-truth.toml (repo root).
#
# CI WIRING
#   scripts/ci-gates.sh runs this check and tests/coverage-truth-selftest.sh in
#   every mode.
#
# USAGE
#   scripts/check-coverage-truth.sh [path/to/coverage-truth.toml]
#   Exits 0 when the manifest conforms to reality; non-zero otherwise.
#   The optional argument lets the self-test point the check at a tampered copy.
#   CI_GATES_OVERRIDE names a gates script to read instead of
#   scripts/ci-gates.sh. The self-test uses it to prove a dropped test step is
#   caught.

set -euo pipefail

# Resolve repo root regardless of where the script is invoked from.
if ROOT="$(git rev-parse --show-toplevel 2>/dev/null)" && [ -n "$ROOT" ]; then
  :
else
  ROOT="$(cd "$(dirname "$0")/.." && pwd)"
fi
cd "$ROOT"

MANIFEST="${1:-coverage-truth.toml}"

if [ ! -f "$MANIFEST" ]; then
  echo "FAIL  manifest not found: $MANIFEST" >&2
  exit 1
fi

if ! command -v python3 >/dev/null 2>&1; then
  echo "FAIL  python3 is required to validate $MANIFEST" >&2
  exit 1
fi

# All real validation happens in Python (TOML parse + reality cross-checks).
# tomllib is stdlib on Python >= 3.11; tomli is the importable backport for
# older Pythons. The validator hard-fails if neither is importable — a missing
# parser must NOT silently pass (that would defeat the whole point).
ROOT="$ROOT" MANIFEST="$MANIFEST" CI_GATES_OVERRIDE="${CI_GATES_OVERRIDE:-}" python3 - <<'PY'
import os
import re
import sys

ROOT = os.environ["ROOT"]
MANIFEST = os.environ["MANIFEST"]

try:
    import tomllib as toml_mod  # Python >= 3.11
except ModuleNotFoundError:
    try:
        import tomli as toml_mod  # backport for Python < 3.11
    except ModuleNotFoundError:
        sys.stderr.write(
            "FAIL  no TOML parser available (need stdlib tomllib on Python>=3.11 "
            "or the `tomli` backport). Cannot validate the manifest.\n"
        )
        sys.exit(2)

errors = []


def err(msg):
    errors.append(msg)


# ── Parse the manifest ────────────────────────────────────────────────────────
try:
    with open(MANIFEST, "rb") as fh:
        data = toml_mod.load(fh)
except Exception as exc:  # noqa: BLE001
    sys.stderr.write(f"FAIL  {MANIFEST} is not valid TOML: {exc}\n")
    sys.exit(2)

# ── [meta] table ──────────────────────────────────────────────────────────────
meta = data.get("meta")
if not isinstance(meta, dict):
    err("[meta] table is missing")
else:
    if not isinstance(meta.get("schema_version"), int) or isinstance(
        meta.get("schema_version"), bool
    ):
        err("[meta].schema_version must be an integer")
    if not isinstance(meta.get("generated_by"), str):
        err("[meta].generated_by must be a string")

units = data.get("unit")
if not isinstance(units, list) or not units:
    sys.stderr.write("FAIL  no [[unit]] rows found in manifest\n")
    sys.exit(2)


# ── Derive reality from the repo (filesystem + CI gate scripts) ───────────────
def list_dirs(parent):
    base = os.path.join(ROOT, parent)
    if not os.path.isdir(base):
        return []
    return sorted(
        f"{parent}/{name}"
        for name in os.listdir(base)
        if os.path.isdir(os.path.join(base, name))
    )


disk_crates = list_dirs("crates")
disk_packages = list_dirs("packages")
disk_units = set(disk_crates) | set(disk_packages)



def code_text(path):
    """The file's non-comment lines, or None when it does not exist."""
    if not os.path.isfile(path):
        return None
    with open(path, "r", encoding="utf-8") as fh:
        return "".join(l for l in fh if not l.lstrip().startswith("#"))


gates_path = os.environ.get("CI_GATES_OVERRIDE") or os.path.join(ROOT, "scripts/ci-gates.sh")
gates_text = code_text(gates_path)
if gates_text is None:
    sys.stderr.write(f"FAIL  {gates_path} not found; cannot derive what CI runs\n")
    sys.exit(2)
# The scripts whose commands count as CI: the gates script and the selector it sources.
ci_texts = [gates_text]
# The `ci` package selector lives in ci/select-packages.sh, which the gates source.
selector_text = gates_text
if "ci/select-packages.sh" in gates_text:
    sel = code_text(os.path.join(ROOT, "ci/select-packages.sh"))
    if sel is None:
        err("scripts/ci-gates.sh sources ci/select-packages.sh but it is missing")
    else:
        selector_text = gates_text + "\n" + sel
        ci_texts.append(sel)
ci_text = "\n".join(ci_texts)

# clippy --all-targets type-checks every target cargo check would, so either compiles every crate.
_cm = re.search(r"cargo (?:check|clippy) --workspace --all-targets([^\n]*)", gates_text)
crates_compiled = bool(_cm)
# A crate the gate command names in `--exclude` is not compiled by it.
compile_excluded = set(re.findall(r"--exclude\s+([A-Za-z0-9_-]+)", _cm.group(1))) if _cm else set()

# migrated_in_ci reality: a gate script applies the unit's seed or migrations.
migrated_paths = set()
for m in re.finditer(r"((?:crates|packages)/[A-Za-z0-9_-]+)/(?:migrations?|seed)/", ci_text):
    migrated_paths.add(m.group(1))

# crate-execution reality: `cargo test ... -p <crate>`, or the `ci` package
# selector naming os.path.join("crates", "<crate>").
crate_executes_paths = set()


def _record_crate_executes(crate):
    candidate = f"crates/{crate}"
    if os.path.isdir(os.path.join(ROOT, candidate)):
        crate_executes_paths.add(candidate)


for line in ci_text.splitlines():
    if re.search(r"\bcargo test\b", line):
        for m in re.finditer(r"-p\s+([A-Za-z0-9_-]+)", line):
            _record_crate_executes(m.group(1))
for m in re.finditer(r'os\.path\.join\("crates",\s*"([A-Za-z0-9_-]+)"\)', selector_text):
    _record_crate_executes(m.group(1))


# A crate whose tests CI runs, and whose test harness applies its own seed to the database every test
# gets (nexum's src/testdb.rs, on melt testpg), is migrated in CI too.
for path in sorted(crate_executes_paths):
    harness = code_text(os.path.join(ROOT, path, "src", "testdb.rs"))
    if (
        harness is not None
        and re.search(r"\bseed_sql\(\)", harness)
        and os.path.isdir(os.path.join(ROOT, path, "seed"))
    ):
        migrated_paths.add(path)


def package_executes(path):
    """True iff a package has a suite the test-unit/test-integration globs run.

    Globs: packages/*/tests/unit and packages/*/tests/integration. A package
    qualifies iff at least one *.test.ts exists directly under either dir.
    """
    for sub in ("tests/unit", "tests/integration"):
        d = os.path.join(ROOT, path, sub)
        if os.path.isdir(d):
            for name in os.listdir(d):
                if name.endswith(".test.ts"):
                    return True
    return False


# ── Per-row structural + reality validation ──────────────────────────────────
REQUIRED = {
    "path": str,
    "kind": str,
    "compiled_in_ci": bool,
    "migrated_in_ci": bool,
    "tests_executed_in_ci": int,
}

seen_paths = set()
manifest_paths = set()

for idx, row in enumerate(units):
    tag = f"[[unit]] #{idx}"
    if not isinstance(row, dict):
        err(f"{tag}: not a table")
        continue

    # Required fields + types (bool is a subclass of int — guard explicitly).
    ok = True
    for field, typ in REQUIRED.items():
        val = row.get(field)
        if field == "tests_executed_in_ci":
            if not isinstance(val, int) or isinstance(val, bool):
                err(f"{tag}: {field} must be an integer")
                ok = False
        elif field in ("compiled_in_ci", "migrated_in_ci"):
            if not isinstance(val, bool):
                err(f"{tag}: {field} must be a bool")
                ok = False
        else:
            if not isinstance(val, typ) or val == "":
                err(f"{tag}: {field} must be a non-empty {typ.__name__}")
                ok = False
    if not ok:
        continue

    path = row["path"]
    tag = f"[[unit]] {path}"
    manifest_paths.add(path)

    if path in seen_paths:
        err(f"{tag}: duplicate path (primary key must be unique)")
        continue
    seen_paths.add(path)

    top = path.split("/", 1)[0]
    expected_kind = {"crates": "crate", "packages": "package"}.get(top)
    if expected_kind is None:
        err(f"{tag}: path must be under crates/ or packages/")
        continue
    if row["kind"] != expected_kind:
        err(f"{tag}: kind={row['kind']!r} but path implies {expected_kind!r}")

    if path not in disk_units:
        err(f"{tag}: path does not exist on disk (stale row?)")
        continue

    teic = row["tests_executed_in_ci"]
    if teic < 0:
        err(f"{tag}: tests_executed_in_ci must be >= 0")

    # compiled_in_ci reality: the gates' `cargo check --workspace` or `cargo clippy --workspace
    # --all-targets` compiles every crate. Nothing typechecks a package.
    real_compiled = (crates_compiled and os.path.basename(path) not in compile_excluded) if top == "crates" else False
    if row["compiled_in_ci"] != real_compiled:
        err(
            f"{tag}: compiled_in_ci={row['compiled_in_ci']} but reality is "
            f"{real_compiled} (scripts/ci-gates.sh cargo check or clippy --workspace --all-targets)"
        )

    # migrated_in_ci reality.
    real_migrated = path in migrated_paths
    if row["migrated_in_ci"] != real_migrated:
        err(
            f"{tag}: migrated_in_ci={row['migrated_in_ci']} but the CI gates' "
            f"reality is {real_migrated}"
        )

    # tests_executed_in_ci truthiness reality.
    if top == "crates":
        # A crate executes iff the CI gates run its tests (parsed above).
        real_executes = path in crate_executes_paths
    else:
        real_executes = package_executes(path)

    if real_executes and teic == 0:
        err(
            f"{tag}: tests_executed_in_ci=0 but CI DOES execute a suite for this "
            f"unit (under-claim — the floor must be >0)"
        )
    if (not real_executes) and teic > 0:
        where = (
            "scripts/ci-gates.sh runs no test of this crate"
            if top == "crates"
            else "no *.test.ts under tests/unit or tests/integration is executed"
        )
        err(
            f"{tag}: tests_executed_in_ci={teic} but CI executes NOTHING for this "
            f"unit ({where} — over-claim)"
        )

# ── Completeness: one row per disk unit, no missing, no stale ────────────────
missing = sorted(disk_units - manifest_paths)
for p in missing:
    err(f"missing manifest row for on-disk unit: {p}")

stale = sorted(manifest_paths - disk_units)
for p in stale:
    err(f"manifest row for non-existent path (stale): {p}")

# ── Report ───────────────────────────────────────────────────────────────────
if errors:
    sys.stderr.write(f"FAIL  {len(errors)} coverage-truth violation(s):\n")
    for e in errors:
        sys.stderr.write(f"  - {e}\n")
    sys.exit(1)

n_crates = sum(1 for r in units if r.get("kind") == "crate")
n_packages = sum(1 for r in units if r.get("kind") == "package")
print(
    f"PASS  {MANIFEST}: {len(units)} units validated against the CI gates "
    f"({n_crates} crates, {n_packages} packages)."
)
PY
