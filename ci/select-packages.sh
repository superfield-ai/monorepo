#!/usr/bin/env bash
# Which packages a feature CI run tests. scripts/ci-gates.sh sources this and calls select_packages after it has
# filled the `packages` array. Run directly, it lists the packages `ci` would test for the current branch:
#
#   bash ci/select-packages.sh            # the branch against main
#   CI_BASE=origin/main bash ci/select-packages.sh
#   CI_FULL=1 bash ci/select-packages.sh  # every package
#
# Since the owner decision of 24 October 2026 (`ci-merge-runs-select-by-package-graph`) a run tests the packages the
# change can reach: the changed packages, everything that depends on them, from `cargo metadata`
# (ci/affected-packages.py), and every package that declares a run-time read of a changed file (`reads`). The changed
# set is every file that differs from the merge base with trunk: commits, staged and unstaged edits, and untracked files
# git does not ignore, so a gate run before a commit tests the uncommitted work. It prints every package it selected
# and skipped with the reason, and writes the same record to $selection_json for the test report. A change that
# cannot be placed in a package selects them all, and so does any trouble reading trunk. The selector and the list of
# documents come from trunk's commit, never from the branch. CI_FULL=1 tests every package. It is a full run by
# hand: nothing schedules one, and there is no backstop for what a scoped run skips (owner decision of 25 October
# 2026, "No backstop" in docs/engineering-strategy.md). CI_TRUNK names the trunk ref (default main). It sets
# `selected`, `run_roundtrip`, `run_cdp`, and `changed_count`.
#
# Level three, the symbol graph (`ci-merge-runs-select-by-symbol-graph`), runs in shadow mode after a scoped answer:
# `sharp symbol-selection` walks rust-analyzer's references from the changed items to the tests that reach them, and
# the answer is stored in the record as `symbol_selection`. It never changes `selected`: the package set runs until
# the owner approves a shadow report. Any trouble records a fallback with the reason. SYMBOL_SELECTION=0 turns it off,
# SHARP_BIN names a built sharp (default: `cargo build -p sharp`), SYMBOL_SELECTION_TIMEOUT bounds it (seconds, 300).

# The packages a CI run tests. With an argument, only the packages whose top
# directory is that one: `list_ci_packages ctl` is the `ctl` lane's set
# (`ctl-import-ci-lane`). ctl's 24 packages are in the unfiltered set too, so a
# diff that touches ctl/** and anything else matches no profile, runs `ci`, and
# still runs ctl's tests. `forge-flow` and `forge-flow-model` live in the shared `crates/` directory
# (`flow-crates-move-to-shared-crates`), so the unfiltered set holds them and the `ctl` lane does not.
# `contextctl` lives in `crates/contextctl` too (`contextctl-library-for-products`), but it is still ctl's
# package: ctl's binaries link it and its tests need ctl's environment, so the `ctl` lane holds it and the
# unfiltered set holds it once.
list_ci_packages() {
  # SCOUT(orphan-code-keep-or-delete-decisions) DOC: decision pending: the Nexum selector branch in the Python below (p["name"] == "nexum")
  # is dropped if Nexum is deleted; tests/coverage-truth-selftest.sh and coverage-truth.toml (path = "crates/nexum")
  # assert nexum is selected and counted, so they change too. The marker sits here: the Python is a string literal.
  # A Wham delete drops the Wham branch too (p["name"] in ("ui-core", "wham-core", ...) and top == "wham").
  cargo metadata --no-deps --format-version 1 | python3 -c '
import json, os, sys
meta = json.load(sys.stdin)
root = meta["workspace_root"]
only = sys.argv[1] if len(sys.argv) > 1 else ""
for p in meta["packages"]:
    rel = os.path.relpath(p["manifest_path"], root)
    top = rel.split(os.sep)[0]
    if p["name"] == "contextctl" and os.path.dirname(rel) == os.path.join("crates", "contextctl"):
        top = "ctl"
    if only and top != only:
        continue
    if top in ("platform", "melt", "ccsd", "anomaly", "ctl"):
        print(p["name"])
    elif os.path.dirname(rel) == os.path.join("studio", "chord-server-rs"):
        print(p["name"])
    elif p["name"] in ("ui-core", "wham-core", "wham-elements", "wham-font", "wham-ui") and top == "wham":
        print(p["name"])
    elif p["name"] == "sharp" and os.path.dirname(rel) == os.path.join("crates", "sharp"):
        print(p["name"])
    elif p["name"] == "nexum" and os.path.dirname(rel) == os.path.join("crates", "nexum"):
        print(p["name"])
    elif p["name"] == "fastenv" and os.path.dirname(rel) == os.path.join("crates", "fastenv"):
        print(p["name"])
    elif p["name"] == "forge-flow" and os.path.dirname(rel) == os.path.join("crates", "flow"):
        print(p["name"])
    elif p["name"] == "forge-flow-model" and os.path.dirname(rel) == os.path.join("crates", "flow-model"):
        print(p["name"])
' "$@"
}

# Write the selection record of a run that tests every package: one entry per package with the reason. Level three
# falls back to the same set, for the same reason.
write_full_record() {
  python3 - "$selection_json" "$1" "${packages[@]}" <<'PY'
import json, sys
out, reason, names = sys.argv[1], sys.argv[2], sys.argv[3:]
record = {"mode": "all", "all_reason": reason, "changed_files": None, "lanes": [],
          "packages": [{"name": n, "selected": True, "reason": reason} for n in names],
          "symbol_selection": {"mode": "shadow", "gates": False, "fallback": True, "fallback_reason": reason,
                               "changed_items": [], "selected_tests": [], "selected_packages": sorted(names),
                               "shadow_diff": None}}
json.dump(record, open(out, "w"), indent=1)
PY
}

# Level three in shadow mode: ask Sharp which tests reach the changed items and store the answer, or the reason it
# falls back, in the record. $1 is the merge base, $2 the changed-files list, $3 the directory holding trunk's selector
# and the `cargo metadata` output. It never changes `selected`.
symbol_select() {
  local base=$1 changed=$2 dir=$3 sharp=${SHARP_BIN:-} err="" out=$3/symbol.json limit=${SYMBOL_SELECTION_TIMEOUT:-300}
  : >"$out"
  if [ "${SYMBOL_SELECTION:-1}" = 0 ]; then
    err="SYMBOL_SELECTION=0: symbol selection is off"
  elif ! grep -q '\.rs$' "$changed"; then
    err="no Rust source changed: symbol selection places Rust items only"
  elif [ -z "$sharp" ]; then
    local tdir
    tdir=$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["target_directory"])' "$dir/meta.json") ||
      tdir=""
    if [ -n "$tdir" ] && cargo build -q -p sharp --bin sharp >"$dir/sharp-build.log" 2>&1; then
      sharp=$tdir/debug/sharp
    else
      err="sharp could not be built: $(tail -n 1 "$dir/sharp-build.log")"
    fi
  fi
  if [ -z "$err" ] && ! timeout "$limit" "$sharp" symbol-selection --base "$base" --metadata "$dir/meta.json" \
    >"$out" 2>"$dir/sharp.err"; then
    err="sharp symbol-selection failed or ran past ${limit}s: $(tail -c 300 "$dir/sharp.err")"
  fi
  if ! python3 "$dir/affected-packages.py" --attach-symbol "$out" --symbol-error "$err" --record "$selection_json"; then
    echo "symbol selection: not recorded (trunk's selector cannot attach it)"
  fi
}

# Why a run tested no package although the tree differs from trunk, or nothing when it tested one or the tree is
# trunk's. $1 is 1 when the cdp-runner tests ran. scripts/ci-gates.sh puts the reason in its last line, so a gate
# that tested nothing never ends in a bare OK.
untested_reason() {
  if [ "${#selected[@]}" -eq 0 ] && [ "${1:-0}" = 0 ] && [ "${changed_count:-0}" -gt 0 ]; then
    printf '%s files differ from trunk and reach no package, so only the file checks and lanes ran\n' "$changed_count"
  fi
}

select_packages() {
  python3 ci/affected-packages.py --selftest
  changed_count=0
  run_roundtrip=1
  run_cdp=1
  selected=("${packages[@]}")
  selection_json=$(mktemp)
  # The trunk the selection is computed against. forgectl reads .forgectl.yaml from `trunk:` there, and so does this.
  local trunk=${CI_TRUNK:-${CI_BASE:-main}}
  # A CI step runs in flowd's private clone of the commit (`run-ci-private-clone`), which has no local `main`: its trunk is
  # `origin/main`. Without this fallback the merge-base below fails and every run tests every package
  # (`ci-selection-finds-trunk-in-private-clone`). A trunk the caller named is never second-guessed.
  if [ -z "${CI_TRUNK:-}${CI_BASE:-}" ] && ! git rev-parse --verify --quiet "$trunk^{commit}" >/dev/null &&
    git rev-parse --verify --quiet "origin/$trunk^{commit}" >/dev/null; then
    trunk=origin/$trunk
  fi
  local why=""
  if [ "${CI_FULL:-0}" = 1 ]; then
    why="CI_FULL=1: every package (a full run by hand; nothing schedules one)"
  elif ! base=$(git merge-base HEAD "$trunk" 2>/dev/null) || [ -z "$base" ]; then
    why="no trunk ref ($trunk) to compare with, so every package runs"
  else
    # Pinned: the selector and the document list come from trunk's commit, never from this branch. A branch that
    # edits ci/affected-packages.py or .forgectl.yaml to select less still gets trunk's answer, and the edit itself
    # is a change to ci/ or .forgectl.yaml, which trunk's selector cannot place in a package, so it selects all.
    pinned=$(mktemp -d)
    changed_file=$pinned/changed
    if ! git show "$trunk:ci/affected-packages.py" >"$pinned/affected-packages.py" 2>/dev/null ||
      ! git show "$trunk:.forgectl.yaml" >"$pinned/forgectl.yaml" 2>/dev/null; then
      why="trunk ($trunk) holds no selector or no .forgectl.yaml, so every package runs"
    else
      # The base against the working tree, not HEAD: commits, staged and unstaged edits (CTL-N-3). Untracked files
      # git does not ignore count too. --no-renames lists a moved file's old path as well as its new one.
      { git diff --name-only --no-renames "$base" && git ls-files --others --exclude-standard; } |
        sort -u >"$changed_file"
      changed_count=$(wc -l <"$changed_file")
      git ls-files '*package.json' | grep -v node_modules >"$pinned/nodes" || true
      grep -rlE --include='*.rs' --exclude-dir=target --exclude-dir=node_modules --exclude-dir=.git \
        'include_(str|bytes)!\("[^"]*(docs/[^"]*|\.md)"\)' . | sed 's|^\./||' >"$pinned/readers" || true
      cargo metadata --format-version 1 >"$pinned/meta.json"
      local scope
      # SCOUT(orphan-code-keep-or-delete-decisions) EDIT: decision pending: drop ",cdp-runner" from the scope if Wham
      # is deleted and cdp-runner does not move out of wham/.
      scope=$(IFS=,; echo "${packages[*]},cdp-runner")
      printf 'changed since %s (commits, staged, unstaged, untracked): %s files; selector and document list from %s (%s)\n' \
        "${base:0:9}" "$changed_count" "$trunk" "$(git rev-parse --short "$trunk")"
      if ! answer=$(python3 "$pinned/affected-packages.py" --metadata "$pinned/meta.json" --changed "$changed_file" \
        --readers "$pinned/readers" --scope "$scope" --nodes "$pinned/nodes" \
        --forgectl-yaml "$pinned/forgectl.yaml" --record "$selection_json"); then
        why="trunk's selector failed, so every package runs"
      elif grep -qE '^(ci/|scripts/|\.forgectl\.yaml$|Cargo\.(lock|toml)$)' "$changed_file"; then
        # Belt and braces: whatever the selector said, a change to the gate, its scripts, or the workspace is
        # tested by everything.
        why="the change touches ci/, scripts/, .forgectl.yaml, Cargo.lock or the workspace manifest, so every package runs"
      elif [ "$answer" = "ALL" ]; then
        why=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["all_reason"])' "$selection_json" 2>/dev/null || true)
        why="${why:-the change cannot be placed in a package}, so every package runs"
      else
        mapfile -t picked <<<"$answer"
        selected=()
        run_roundtrip=0
        run_cdp=0
        for n in "${picked[@]}"; do
          [ -z "$n" ] && continue
          # SCOUT(orphan-code-keep-or-delete-decisions) EDIT: decision pending: the run_cdp flag goes with Wham unless
          # cdp-runner moves out of wham/.
          [ "$n" = cdp-runner ] && run_cdp=1
          for p in "${packages[@]}"; do [ "$p" = "$n" ] && selected+=("$n"); done
        done
        skipped=()
        for p in "${packages[@]}"; do
          keep=0
          for n in "${selected[@]}"; do [ "$p" = "$n" ] && keep=1; done
          [ "$keep" = 0 ] && skipped+=("$p")
        done
        printf 'SELECTED %s packages:\n' "${#selected[@]}"
        python3 -c '
import json, sys
for p in json.load(open(sys.argv[1]))["packages"]:
    if p["selected"]:
        print("  " + p["name"] + ": " + p["reason"])
' "$selection_json"
        printf 'SKIPPED %s packages, not reachable from the change: %s\n' "${#skipped[@]}" "${skipped[*]:-none}"
        printf 'SKIPPED reason, every one: no file changed in it, and nothing it depends on changed\n'
        symbol_select "$base" "$changed_file" "$pinned"
      fi
    fi
    rm -rf "$pinned"
  fi
  if [ -n "$why" ]; then
    selected=("${packages[@]}")
    run_cdp=1
    echo "full run: $why"
    write_full_record "$why"
  fi
  # The git round trip is Platform's, so it runs only when Platform is in the
  # selection: the ctl lane selects ctl's packages alone and must not report a
  # step it never takes.
  run_roundtrip=0
  for n in "${selected[@]}"; do [ "$n" = superfield-platform ] && run_roundtrip=1; done
  printf 'testing %s of %s packages (git round trip: %s, cdp-runner unit tests: %s)\n' \
    "${#selected[@]}" "${#packages[@]}" "$run_roundtrip" "$run_cdp"
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  set -euo pipefail
  cd "$(dirname "$0")/.."
  mapfile -t packages < <(list_ci_packages)
  select_packages >&2
  printf '%s\n' "${selected[@]}"
fi
