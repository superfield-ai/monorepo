# Decisions

One entry per non-obvious choice: date, choice, alternatives, reason.

## 2026-09-29: testpg uses the docker CLI for now
Choice: `melt-runtime::testpg` shells out to `docker` until the native OCI launcher exists (M9).
Alternatives: build the native launcher first; use a locally installed Postgres server (none is installed here).
Reason: every later milestone needs real-Postgres tests today. The `TestPg` API does not expose Docker, so the backend swaps without touching callers.
