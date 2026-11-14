#!/usr/bin/env bash
# check-doc-prettier.sh — Markdown prettier coverage (issue #903).
#
# PURPOSE
#   The root `format:check` script no longer inspects markdown (it targets only
#   non-markdown source). Markdown formatting is therefore enforced here, in
#   every CI gate mode, so a markdown-only branch cannot land an unformatted
#   `.md` file.
#
# CHECKED SET
#   The checked set is explicit and must subsume every markdown file that is not
#   legitimately exempt via `.prettierignore`:
#     - *.md                       (repo root, e.g. workproduct-format-*.md)
#     - .agents/*.md               (agent instructions/warnings)
#     - docs/**/*.md               (all durable docs, including testing-invariants.md)
# SCOUT(orphan-code-keep-or-delete-decisions) DOC: decision pending: remove the evals/**/*.md header line below if evals/ is deleted.
#     - evals/**/*.md              (eval scenarios and seeds, e.g. todo-app README)
#     - crates/**/docs/**/*.md     (per-crate doc sets, including Sharp and fastenv)
#     - crates/**/README.md        (crate READMEs)
#
# IGNORED FILES
#   Gitignored files are never checked. Prettier reads .gitignore and
#   .prettierignore by default, and this script passes no --ignore-path.
#
# CI_WIRING
#   scripts/ci-gates.sh runs it in every mode, including the docs profile that
#   forgectl runs on a markdown-only branch.
#
# PRETTIER
#   The pinned prettier on PATH (scripts/pinned-prettier.sh, ci/prettier.version).
#   The CI job has no egress, so this script never downloads prettier.
#
# USAGE
#   scripts/check-doc-prettier.sh
#   Exits 0 when all checked markdown is formatted; non-zero otherwise.

set -euo pipefail

if ROOT="$(git rev-parse --show-toplevel 2>/dev/null)" && [ -n "$ROOT" ]; then
  :
else
  ROOT="$(cd "$(dirname "$0")/.." && pwd)"
fi
cd "$ROOT"

source scripts/pinned-prettier.sh
require_pinned_prettier

# Quoted globs are passed to Prettier so it resolves them (and so a zero-match
# glob fails loudly instead of being silently skipped).
# SCOUT(orphan-code-keep-or-delete-decisions) DOC: decision pending: if evals/ is deleted, drop the 'evals/**/*.md'
# glob below and its line in the header (a zero-match glob fails this check).
prettier --check \
  '*.md' \
  '.agents/*.md' \
  'docs/**/*.md' \
  'evals/**/*.md' \
  'crates/**/docs/**/*.md' \
  'crates/**/README.md'
