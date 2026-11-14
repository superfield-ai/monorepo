#!/usr/bin/env bash
# Wham stays in the tree and runs in no default gate mode (owner decision of 14 November 2026: Wham is kept as
# research; docs/engineering-strategy.md "What CI evidence covers", feature
# wham-out-of-default-gates-cdp-runner-moves-out). Its packages are every package under wham/ and
# melt/examples/wham-demo. `bash scripts/ci-gates.sh wham` is the one mode that builds and tests them.
#
# The check fails when
#   1. the `wham_packages` list in scripts/ci-gates.sh is not exactly the Wham packages of the workspace, so an
#      `--exclude` would miss one (or name a package that is gone),
#   2. a package outside Wham depends on a Wham package, so a default build would compile Wham (cdp-runner, which
#      melt-telemetry, melt-ui and web-reference link, must link no Wham crate), or
#   3. ci/select-packages.sh names a Wham package, so `ci` could select one.
#
#   bash ci/check-wham-excluded.sh            # check this checkout
#   bash ci/check-wham-excluded.sh --selftest # the check passes here and fails by name on each planted defeat
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)

# $1 cargo metadata JSON, $2 the root the gate scripts live under. Prints one line per violation.
verdict() {
  python3 - "$1" "$2" <<'PY'
import json, os, re, sys
meta = json.load(open(sys.argv[1]))
root = sys.argv[2]
ws = meta["workspace_root"]
def is_wham(p):
    rel = os.path.relpath(p["manifest_path"], ws)
    return rel.startswith("wham" + os.sep) or rel.startswith(os.path.join("melt", "examples", "wham-demo") + os.sep)
members = set(meta["workspace_members"])
pkgs = [p for p in meta["packages"] if p["id"] in members]
wham = {p["name"] for p in pkgs if is_wham(p)}
out = []
text = open(os.path.join(root, "scripts", "ci-gates.sh")).read()
m = re.search(r"^wham_packages=\(([^)]*)\)", text, re.M)
listed = set(m.group(1).split()) if m else set()
for n in sorted(wham - listed):
    out.append(f"wham exclusion check: Wham package {n} is not in wham_packages of scripts/ci-gates.sh, so no gate excludes it")
for n in sorted(listed - wham):
    out.append(f"wham exclusion check: wham_packages of scripts/ci-gates.sh names {n}, which is no Wham package")
for p in pkgs:
    if p["name"] in wham:
        continue
    for d in p["dependencies"]:
        if d["name"] in wham:
            out.append(f"wham exclusion check: {p['name']} depends on Wham package {d['name']} ({d.get('kind') or 'normal'}), so a default build compiles Wham")
sel = open(os.path.join(root, "ci", "select-packages.sh")).read()
for n in sorted(wham):
    if re.search(r'(?<![\w-])' + re.escape(n) + r'(?![\w-])', "\n".join(l for l in sel.splitlines() if not l.lstrip().startswith("#"))):
        out.append(f"wham exclusion check: ci/select-packages.sh names Wham package {n}, so `ci` could select it")
print("\n".join(out))
PY
}

check() {
  local meta=$1 bad
  bad=$(verdict "$meta" "$root")
  if [ -n "$bad" ]; then echo "$bad" >&2; return 1; fi
}

selftest() {
  local work
  work=$(mktemp -d)
  trap 'rm -rf "$work"' RETURN
  cargo metadata --no-deps --format-version 1 --offline >"$work/meta.json"
  check "$work/meta.json" || { echo "selftest: the checkout fails its own check" >&2; return 1; }
  # Defeat 1: cdp-runner gains a wham-core dependency. The check must fail and name both crates.
  python3 - "$work/meta.json" "$work/defeat.json" <<'PY'
import json, sys
m = json.load(open(sys.argv[1]))
for p in m["packages"]:
    if p["name"] == "cdp-runner":
        p["dependencies"].append({"name": "wham-core", "kind": None})
json.dump(m, open(sys.argv[2], "w"))
PY
  if out=$(check "$work/defeat.json" 2>&1); then echo "selftest: a wham-core dependency of cdp-runner was not caught" >&2; return 1; fi
  case "$out" in *"cdp-runner depends on Wham package wham-core"*) ;; *) echo "selftest: the failure does not name cdp-runner and wham-core: $out" >&2; return 1 ;; esac
  # Defeat 2: a Wham package missing from the exclude list.
  mkdir -p "$work/t/scripts" "$work/t/ci"
  sed 's/^\(wham_packages=(.*\) wham-font\(.*\)$/\1\2/' "$root/scripts/ci-gates.sh" >"$work/t/scripts/ci-gates.sh"
  cp "$root/ci/select-packages.sh" "$work/t/ci/"
  if out=$(verdict "$work/meta.json" "$work/t" | grep .); then :; else echo "selftest: a Wham package missing from wham_packages was not caught" >&2; return 1; fi
  case "$out" in *"wham-font is not in wham_packages"*) ;; *) echo "selftest: the failure does not name wham-font: $out" >&2; return 1 ;; esac
  # Defeat 3: the selector names a Wham package.
  cp "$root/scripts/ci-gates.sh" "$work/t/scripts/ci-gates.sh"
  { cat "$root/ci/select-packages.sh"; printf 'echo ui-core\n'; } >"$work/t/ci/select-packages.sh"
  if out=$(verdict "$work/meta.json" "$work/t" | grep .); then :; else echo "selftest: a selector naming ui-core was not caught" >&2; return 1; fi
  echo "wham exclusion check selftest: ok (3 defeats caught by name)"
}

if [ "${1:-}" = --selftest ]; then
  selftest
else
  meta=$(mktemp)
  trap 'rm -f "$meta"' EXIT
  (cd "$root" && cargo metadata --no-deps --format-version 1 --offline >"$meta")
  check "$meta"
  echo "wham exclusion check: no gate builds or tests a Wham package, and no package outside Wham links one"
fi
