#!/usr/bin/env bash
# check-doc-conformance.sh — Assert docs/architecture.md and key in-code comments
# describe the running appliance accurately, per the 2026-06-18 conformance
# review (code-reviews/product-progress-2026-06-18T191613.md, issue #705).
#
# Each assertion below corresponds to a doc-drift correction. If any claim
# regresses (a corrected line is reverted), the matching check fails and the
# script exits non-zero, failing CI.
#
# Run locally:   scripts/check-doc-conformance.sh
# Exits 0 when all checks pass, 1 otherwise.

set -uo pipefail

# Resolve repo root regardless of where the script is invoked from.
if ROOT="$(git rev-parse --show-toplevel 2>/dev/null)" && [ -n "$ROOT" ]; then
  :
else
  ROOT="$(cd "$(dirname "$0")/.." && pwd)"
fi
cd "$ROOT"

AGENT_ENSURE=".agents/agent-ensure-feature.md"
TESTING_INV="docs/testing-invariants.md"
AGENT_WARN=".agents/agent-warnings.md"
# SCOUT(orphan-code-keep-or-delete-decisions) DOC: decision pending: removed with the todo-app block further down if evals/ is deleted.
TODO_APP_README="evals/scenarios/todo-app/README.md"

fail=0

pass() { printf 'PASS  %s\n' "$1"; }
note_fail() { printf 'FAIL  %s\n' "$1"; fail=1; }

# Assert a grep pattern MATCHES in a file.
assert_match() {
  local desc="$1" pattern="$2" file="$3"
  if grep -niE "$pattern" "$file" >/dev/null; then
    pass "$desc"
  else
    note_fail "$desc (expected /$pattern/ to match in $file)"
  fi
}

# Assert a grep pattern does NOT match in a file.
assert_absent() {
  local desc="$1" pattern="$2" file="$3"
  if grep -niE "$pattern" "$file" >/dev/null; then
    note_fail "$desc (did not expect /$pattern/ to match in $file)"
  else
    pass "$desc"
  fi
}

# --- .agents/agent-ensure-feature.md (issue #763) ---------------------------

# SCOUT(orphan-code-keep-or-delete-decisions) DOC: decision pending: item 13 below asserts Nexum's CI wiring; remove
# it (its assert_absent and assert_match lines) if Nexum is deleted.
# 13. The nexum embedder must NOT be verified by a manual local command. The
#     forgectl CI gate (`scripts/ci-gates.sh ci`) runs `cargo test -p nexum`,
#     and no nexum test is #[ignore]d (nexum-architecture-and-test-harness);
#     agent-ensure-feature.md must point at that gate, not instruct a hand-run
#     `cargo test -p nexum … --ignored`. This closes the gap (#763) that let
#     the embedder merge unexecuted.
# The manual form is `cargo test … -p nexum … -- --ignored` (a bare `--ignored`).
assert_absent "agent-ensure-feature.md has no manual nexum embedder verify" \
  "cargo test .*-p nexum.* -- +--ignored" "$AGENT_ENSURE"
assert_match "agent-ensure-feature.md points at the CI-backed embedder job" \
  "nexum embedder coverage" "$AGENT_ENSURE"
assert_match "agent-ensure-feature.md names the gate that runs nexum's tests" \
  "scripts/ci-gates.sh ci. runs .cargo test -p nexum." "$AGENT_ENSURE"

# SCOUT(docs-reconcile-canonical-documents-with-code) TEST: defeat check: keep every AGENT_WARN assert_match (INV1 to
# INV4 and the curated-filterset and check-coverage-truth block) passing after retiring the entries; proposed name
# `agent_warnings_entries_retired_keep_asserted_strings`.
# --- docs/testing-invariants.md + .agents/agent-warnings.md (issue #768) -----

# The four executed-coverage testing invariants must be recorded — in full and
# by name — in BOTH the durable doc and the agent-warnings nag list. Each pair
# of assertions fails LOUDLY if an invariant's heading or its decisive key
# phrase is removed from either file, so the policy cannot silently rot.
# (Canonical wording: _shared/test-coverage-policy.md; CLAUDE.md "Test-coverage
# invariants".)

# Invariant 1 — Loud-skip, never silent-skip (names the silent-skip antipatterns).
assert_match "INV1 loud-skip-never-silent-skip named (testing-invariants)" \
  "loud-skip, never silent-skip" "$TESTING_INV"
assert_match "INV1 loud-skip-never-silent-skip named (agent-warnings)" \
  "loud-skip, never silent-skip" "$AGENT_WARN"
assert_match "INV1 names the silent-skip antipattern t.Skip() (testing-invariants)" \
  "t\.Skip\(\)" "$TESTING_INV"
assert_match "INV1 names the silent-skip antipattern t.Skip() (agent-warnings)" \
  "t\.Skip\(\)" "$AGENT_WARN"

# Invariant 2 — Exit 0 ≠ tested (names the no-tests-collected-is-red convention).
assert_match "INV2 exit-0-not-tested named (testing-invariants)" \
  "exit 0 ≠ tested" "$TESTING_INV"
assert_match "INV2 exit-0-not-tested named (agent-warnings)" \
  "exit 0 ≠ tested" "$AGENT_WARN"
assert_match "INV2 names --no-tests=fail (testing-invariants)" \
  "no-tests=fail" "$TESTING_INV"
assert_match "INV2 names --no-tests=fail (agent-warnings)" \
  "no-tests=fail" "$AGENT_WARN"

# Invariant 3 — Runtime behaviour needs an executed-in-CI assertion (doc-grep is
# NOT coverage).
assert_match "INV3 runtime-behaviour-needs-executed-assertion named (testing-invariants)" \
  "runtime behaviour needs an executed-in-CI assertion" "$TESTING_INV"
assert_match "INV3 runtime-behaviour-needs-executed-assertion named (agent-warnings)" \
  "runtime behaviour needs an executed-in-CI assertion" "$AGENT_WARN"
assert_match "INV3 states doc-grep/lint/compile are not coverage (testing-invariants)" \
  "are \*\*not\*\* coverage" "$TESTING_INV"
assert_match "INV3 states doc-grep/lint/compile are not coverage (agent-warnings)" \
  "are \*\*not\*\* coverage" "$AGENT_WARN"

# Invariant 4 — CI must cover the languages present (a per-language
# test-executing job in the required contexts).
assert_match "INV4 required-checks-cover-languages named (testing-invariants)" \
  "CI must cover the languages present" "$TESTING_INV"
assert_match "INV4 required-checks-cover-languages named (agent-warnings)" \
  "CI must cover the languages present" "$AGENT_WARN"
assert_match "INV4 names a per-language test-executing job (testing-invariants)" \
  "test-executing.*job" "$TESTING_INV"
assert_match "INV4 names a per-language test-executing job (agent-warnings)" \
  "test-executing.*job" "$AGENT_WARN"

# --- Curated rust-test-seam filterset exclusion + --workspace over-claim (#789)
# The stranded knowledge-capture (#789) must stay durable in the agent-warnings
# nag list, so the curated-filterset exclusion and the check-coverage-truth.sh
# `--workspace` over-claim risk cannot silently rot back to ephemeral local
# state. Each assertion fails LOUDLY if its decisive phrase is removed.
assert_match "curated nextest filterset exclusion named (agent-warnings)" \
  "Curated nextest filterset hides a real DB-test failure class" "$AGENT_WARN"
assert_match "curated filterset names the workspace_id schema gap (agent-warnings)" \
  "workspace_id.*NOT-NULL/FK back-fill" "$AGENT_WARN"
assert_match "curated filterset documents re-inclusion conditions (agent-warnings)" \
  "Re-inclusion conditions" "$AGENT_WARN"
assert_match "check-coverage-truth.sh --workspace over-claim risk named (agent-warnings)" \
  "check-coverage-truth.sh.*over-claim risk" "$AGENT_WARN"

# SCOUT(orphan-code-keep-or-delete-decisions) DOC: decision pending: if evals/ is deleted, this block and the
# TODO_APP_README variable at the top go with it.
# --- evals/scenarios/todo-app/README.md (issue #906) ------------------------

# The README must not claim the scenario is documentation-only / has no runner.
assert_absent "todo-app README stale banner removed" \
  "Documentation only|no runner code.*exists yet" "$TODO_APP_README"

# The README must name the unauthenticated GET / placeholder surface that the
# browser-smoke screenshot actually captures, so it does not over-claim Studio UI
# coverage (issue #906).
assert_match "todo-app README names unauthenticated placeholder surface" \
  "unauthenticated \`GET /\` placeholder surface" "$TODO_APP_README"

# --- crates/fastenv/docs: always rootless (fastenv-spec-always-rootless) ------

# Owner decision 14 October 2026: fastenv is ALWAYS rootless, and docker and
# fastenv are mutually exclusive CI isolation backends. The core doctor table
# must list no privileged check as Required, and the PRD must keep the RL and N
# claims, the backend rule, and the open isolation-strength decision.
FASTENV_PRD="crates/fastenv/docs/prd.md"
FASTENV_ARCH="crates/fastenv/docs/architecture.md"
assert_absent "fastenv doctor lists no privileged check as Required" \
  "^\| \`(kvm_device|cpu_[a-z_]+|firecracker_binary|crun_binary|dev_net_tun|overlayfs)\` +\| Required" \
  "$FASTENV_ARCH"
assert_match "fastenv PRD states the always-rootless invariant" \
  "fastenv is ALWAYS rootless" "$FASTENV_PRD"
assert_match "fastenv PRD keeps the last RL claim" "\*\*RL-10\*\*" "$FASTENV_PRD"
assert_match "fastenv PRD keeps the last negative invariant" "\*\*N-9\*\*" "$FASTENV_PRD"
assert_match "fastenv PRD states docker and fastenv are mutually exclusive" \
  "mutually exclusive CI isolation backends" "$FASTENV_PRD"
assert_match "fastenv architecture states docker and fastenv are mutually exclusive" \
  "mutually exclusive CI isolation backends" "$FASTENV_ARCH"
assert_match "fastenv isolation strength is decided as the host grant (OD-5)" \
  "Decided 19 October 2026, option \\(c\\)" "$FASTENV_ARCH"

# --- crates/fastenv/docs: eBPF extension disposition (fastenv-ebpf-extension-disposition) ---

# The optional eBPF extension is unsupported and not approved. Core never loads
# BPF (prd.md N-4) and never requires the extension (RL-9, N-8). A future
# implementation needs an owning approved extension spec; eBPF is never the
# primary isolation boundary (PRD non-goals).
FASTENV_EBPF="crates/fastenv/docs/scout/ebpf-extension-disposition.md"
assert_match "fastenv eBPF extension disposition records unsupported status" \
  "unsupported, not approved" "$FASTENV_EBPF"
assert_match "fastenv eBPF extension requires an owning approved extension spec" \
  "owning approved extension spec" "$FASTENV_EBPF"
assert_match "fastenv architecture links the eBPF extension disposition" \
  "ebpf-extension-disposition" "$FASTENV_ARCH"
assert_absent "fastenv core never requires the eBPF extension" \
  "core (profile )?requires .*fastenv-ext-ebpf" "$FASTENV_EBPF"
assert_absent "fastenv eBPF is never the primary isolation boundary" \
  "eBPF is the primary isolation boundary" "$FASTENV_EBPF"

# --- melt/docs: melt-auth status (melt-auth-browser-session-login) ------------

# Browser session cookies and passkeys are built. The melt-auth status line in
# the architecture table and the AUTH row of the blueprint triage must not say
# they are pending, and the architecture row names both modules.
MELT_ARCH="melt/docs/architecture.md"
MELT_TRIAGE="melt/docs/blueprint/triage.md"
assert_absent "melt-auth status does not say passkeys or cookies are pending" \
  "^\| .melt-auth. \|.*(passkeys|cookies)[^.|]*(pending|not built)" "$MELT_ARCH"
assert_match "melt-auth status names the session and passkey modules" \
  "^\| .melt-auth. \|.*browser session cookies.*passkeys .*webauthn_rp" "$MELT_ARCH"
assert_absent "melt triage AUTH row does not list passkeys and cookies as open" \
  "^\| AUTH \|[^|]*\|[^|]*\| Passkeys and cookies\." "$MELT_TRIAGE"

# --- melt/docs: melt-cred leases and socket (melt-cred-leases-and-local-socket)

# Leases, revoke and the local socket are built. The melt-cred status row and
# the crate header must not say they are pending, and both name the modules.
MELT_CRED_LIB="melt/crates/melt-cred/src/lib.rs"
assert_absent "melt-cred status does not say leases or the socket are pending" \
  "^\| .melt-cred. \|.*(leases|local socket)[^|]*pending" "$MELT_ARCH"
assert_match "melt-cred status names the lease and socket modules" \
  "^\| .melt-cred. \|.*Leases \(.lease.\).*socket \(.socket.\).*SO_PEERCRED" "$MELT_ARCH"
assert_absent "melt-cred lib.rs header does not list leases or the socket as not built" \
  "not built yet:.*(leases|revocation|local socket)" "$MELT_CRED_LIB"
assert_match "melt-cred lib.rs header names the lease and socket modules" \
  "^//! .lease. \(scoped.*" "$MELT_CRED_LIB"

# ----------------------------------------------------------------------------

if [ "$fail" -ne 0 ]; then
  echo
  echo "Doc-conformance check FAILED — a document or an in-code comment"
  echo "has drifted from the running system. See issue #705."
  exit 1
fi

echo
echo "Doc-conformance check passed."
exit 0
