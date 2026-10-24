#!/usr/bin/env bash
# Which packages a feature CI run tests. scripts/ci-gates.sh sources this and calls select_packages after it has
# filled the `packages` array. Run directly, it lists the packages `ci` would test for the current branch:
#
#   bash ci/select-packages.sh            # the branch against main
#   CI_BASE=origin/main bash ci/select-packages.sh
#   CI_FULL=1 bash ci/select-packages.sh  # every package
#
# With CI_AFFECTED=1 a quick local check tests only the packages a change can reach: the changed ones and everything
# that depends on them, from `cargo metadata` (ci/affected-packages.py), and prints which packages it skipped. A change
# that cannot be placed in a package selects them all. Without CI_AFFECTED=1, which is what the forgectl CI command and
# every run that counts toward a merge use, every package runs. It sets `selected` and `run_roundtrip`.

# The packages a CI run tests. With an argument, only the packages whose top
# directory is that one: `list_ci_packages ctl` is the `ctl` lane's set
# (`ctl-import-ci-lane`). ctl's 26 packages are in the unfiltered set too, so a
# diff that touches ctl/** and anything else matches no profile, runs `ci`, and
# still runs ctl's tests.
list_ci_packages() {
  cargo metadata --no-deps --format-version 1 | python3 -c '
import json, os, sys
meta = json.load(sys.stdin)
root = meta["workspace_root"]
only = sys.argv[1] if len(sys.argv) > 1 else ""
for p in meta["packages"]:
    rel = os.path.relpath(p["manifest_path"], root)
    top = rel.split(os.sep)[0]
    if only and top != only:
        continue
    if top in ("platform", "melt", "ccsd", "anomaly", "ctl"):
        print(p["name"])
    elif os.path.dirname(rel) == os.path.join("studio", "chord-server-rs"):
        print(p["name"])
    elif p["name"] in ("ui-core", "wham-core", "wham-elements", "wham-ui") and top == "wham":
        print(p["name"])
    elif p["name"] == "sharp" and os.path.dirname(rel) == os.path.join("crates", "sharp"):
        print(p["name"])
    elif p["name"] == "sf-db" and os.path.dirname(rel) == os.path.join("crates", "sf-db"):
        print(p["name"])
    elif p["name"] == "nexum" and os.path.dirname(rel) == os.path.join("crates", "nexum"):
        print(p["name"])
' "$@"
}

select_packages() {
  python3 ci/affected-packages.py --selftest
  run_roundtrip=1
  selected=("${packages[@]}")
  if [ "${CI_AFFECTED:-0}" != 1 ] || [ "${CI_FULL:-0}" = 1 ]; then
    # The default, and what the forgectl CI command runs: a run that counts toward a merge tests every package.
    echo "full run: every package (CI_AFFECTED=1 selects only the packages a change reaches, for a quick local check)"
  elif base=$(git merge-base HEAD "${CI_BASE:-main}" 2>/dev/null) && [ -n "$base" ]; then
    changed_file=$(mktemp)
    readers_file=$(mktemp)
    meta_file=$(mktemp)
    git diff --name-only "$base" HEAD >"$changed_file"
    grep -rlE --include='*.rs' --exclude-dir=target --exclude-dir=node_modules --exclude-dir=.git \
      'include_(str|bytes)!\("[^"]*(docs/[^"]*|\.md)"\)' . | sed 's|^\./||' >"$readers_file" || true
    cargo metadata --format-version 1 >"$meta_file"
    scope=$(IFS=,; echo "${packages[*]}")
    printf 'changed since %s: %s files\n' "${base:0:9}" "$(wc -l <"$changed_file")"
    answer=$(python3 ci/affected-packages.py --metadata "$meta_file" --changed "$changed_file" \
      --readers "$readers_file" --scope "$scope")
    rm -f "$changed_file" "$readers_file" "$meta_file"
    if [ "$answer" = "ALL" ]; then
      echo "the change cannot be placed in a package, so every package runs"
    else
      mapfile -t picked <<<"$answer"
      selected=()
      run_roundtrip=0
      for n in "${picked[@]}"; do
        [ -z "$n" ] && continue
        [ "$n" = superfield-platform ] && run_roundtrip=1
        for p in "${packages[@]}"; do [ "$p" = "$n" ] && selected+=("$n"); done
      done
      skipped=()
      for p in "${packages[@]}"; do
        keep=0
        for n in "${selected[@]}"; do [ "$p" = "$n" ] && keep=1; done
        [ "$keep" = 0 ] && skipped+=("$p")
      done
      printf 'SKIPPED %s packages, not reachable from the change: %s\n' "${#skipped[@]}" "${skipped[*]:-none}"
    fi
  else
    echo "no trunk to compare with: every package"
  fi
  # The git round trip is Platform's, so it runs only when Platform is in the
  # selection: the ctl lane selects ctl's packages alone and must not report a
  # step it never takes.
  run_roundtrip=0
  for n in "${selected[@]}"; do [ "$n" = superfield-platform ] && run_roundtrip=1; done
  printf 'testing %s of %s packages (git round trip: %s)\n' \
    "${#selected[@]}" "${#packages[@]}" "$run_roundtrip"
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  set -euo pipefail
  cd "$(dirname "$0")/.."
  mapfile -t packages < <(list_ci_packages)
  select_packages >&2
  printf '%s\n' "${selected[@]}"
fi
