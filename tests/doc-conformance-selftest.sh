#!/usr/bin/env bash
# tests/doc-conformance-selftest.sh — executed negative check for issue #906.
#
# Copies the asserted doc set into a temp tree, reintroduces the stale README
# banner, removes the unauthenticated-placeholder sentence, and asserts that
# scripts/check-doc-conformance.sh fails loudly and names each failing
# assertion.
#
# Wired into scripts/ci-gates.sh, so it runs in every forgectl CI mode.

set -euo pipefail

# Resolve repo root from the script location so the self-test runs correctly in
# CI containers (including shallow checkouts) even if git's top-level lookup
# is momentarily unavailable.
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

# SCOUT(orphan-code-keep-or-delete-decisions) TEST: decision pending: removed or retargeted with the todo-app block of
# scripts/check-doc-conformance.sh if evals/ is deleted.
README="evals/scenarios/todo-app/README.md"
SCRIPT="scripts/check-doc-conformance.sh"

# Copy the working tree into a temp tree, then mutate only the README. We avoid
# git commands here because CI containers may flag the checkout as a dubious
# ownership repository, which would make `git ls-files` fail before we can use
# it. The temp tree is not a git repo, so check-doc-conformance.sh resolves its
# root from $(dirname "$0")/.., i.e. the temp tree itself.
TMP_TREE="$TMP/tree"
mkdir -p "$TMP_TREE"
# Skip build output: target/ holds tens of gigabytes and no document. Skip
# .forge-tmp too: forgectl points TMPDIR there, so it holds this temp tree.
find . -mindepth 1 -maxdepth 1 -not -name '.git' -not -name target -not -name node_modules \
  -not -name .forge-tmp -exec cp -a {} "$TMP_TREE/" \;

# Zero-assertions guard: the asserted file must exist in the temp tree.
if [ ! -f "$TMP_TREE/$README" ]; then
  echo "ERROR: temp copy of $README missing" >&2
  exit 1
fi

# Reintroduce the stale banner (issue #906a): replace the first 5 lines with the
# old text. This must trigger the assert_absent check.
{
  printf '> **Documentation only.** This is the spec for the first scenario; no runner code\n> exists yet. It is the concrete instance of the Tier-2 scenario eval in\n> [`docs/eval-design.md`](../../../docs/eval-design.md).\n\n'
  tail -n +6 "$TMP_TREE/$README"
} > "$TMP_TREE/$README.new"
mv "$TMP_TREE/$README.new" "$TMP_TREE/$README"

# Remove the unauthenticated-placeholder sentence (issue #906b). This must
# trigger the assert_match check.
sed -i '/unauthenticated `GET \/` placeholder surface/d' "$TMP_TREE/$README"

# Plant the eBPF defeat regressions (fastenv-ebpf-extension-disposition): make a
# core profile require the extension, and make eBPF the primary isolation
# boundary. Both must trigger the assert_absent checks.
FASTENV_EBPF="$TMP_TREE/crates/fastenv/docs/scout/ebpf-extension-disposition.md"
if [ ! -f "$FASTENV_EBPF" ]; then
  echo "ERROR: temp copy of $FASTENV_EBPF missing" >&2
  exit 1
fi
printf '\nThe core profile requires fastenv-ext-ebpf.\n\neBPF is the primary isolation boundary.\n' >> "$FASTENV_EBPF"

# Plant the melt-auth status regression (melt-auth-browser-session-login): the
# architecture row says passkeys and cookies are pending again.
MELT_ARCH="$TMP_TREE/melt/docs/architecture.md"
sed -i 's/^| `melt-auth` | partial | .*/| `melt-auth` | partial | JWTs, revocation. Passkeys and cookies are pending. |/' "$MELT_ARCH"

# Run the conformance script against the temp tree.
echo "Running scripts/check-doc-conformance.sh against regressed temp tree..."
set +e
# TMPDIR may sit inside the checkout (forgectl uses .forge-tmp). The ceiling stops
# git from finding the real checkout above the temp tree, so the script checks the copy.
(cd "$TMP_TREE" && GIT_CEILING_DIRECTORIES="$TMP" bash "$SCRIPT") >"$TMP/out.txt" 2>&1
status=$?
set -e

# Print the regressed copy's output with a label on every line. Printed raw, its
# FAIL lines read as a trunk failure in the gate log (an agent reported exactly
# that on 20 October 2026), when the real check passed one step earlier.
sed 's/^/  [selftest, regressed copy] /' "$TMP/out.txt"

# The conformance check must fail against the regressed README.
if [ "$status" -eq 0 ]; then
  echo "ERROR: check-doc-conformance.sh passed against regressed README" >&2
  exit 1
fi

# Zero-assertions guard: both new assertions must appear by name in the output,
# proving they executed and were not silently skipped or typo'd.
grep -F "todo-app README stale banner removed" "$TMP/out.txt" >/dev/null
grep -F "todo-app README names unauthenticated placeholder surface" "$TMP/out.txt" >/dev/null
grep -F "fastenv core never requires the eBPF extension" "$TMP/out.txt" >/dev/null
grep -F "fastenv eBPF is never the primary isolation boundary" "$TMP/out.txt" >/dev/null
grep -F "FAIL  melt-auth status does not say passkeys or cookies are pending" "$TMP/out.txt" >/dev/null
grep -F "FAIL  melt-auth status names the session and passkey modules" "$TMP/out.txt" >/dev/null

# The failure output must name the regressed phrasing.
grep -iE "Documentation only|no runner code|exists yet" "$TMP/out.txt" >/dev/null
grep -iE "unauthenticated.*placeholder|placeholder.*unauthenticated" "$TMP/out.txt" >/dev/null

# The real tree must pass, and the gate log must carry no bare FAIL line from
# this self-test: every line of the regressed copy's output is labelled above.
if ! bash "$SCRIPT" >"$TMP/real.txt" 2>&1; then
  echo "ERROR: check-doc-conformance.sh failed against the real tree" >&2
  cat "$TMP/real.txt" >&2
  exit 1
fi
if grep -E '^FAIL' "$TMP/real.txt"; then
  echo "ERROR: check-doc-conformance.sh printed a FAIL line on the real tree" >&2
  exit 1
fi

echo "doc-conformance self-test passed"
