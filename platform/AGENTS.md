# Working in Platform

This file holds instructions only. Platform's facts, decisions, and rules live in its canonical documents and in the strategy.

## Read first

1. The root [AGENTS.md](../AGENTS.md). It gives the workctl and forgectl loop commands.
2. [docs/engineering-strategy.md](../docs/engineering-strategy.md).
3. Platform's canonical documents in [docs/](docs): `prd.md`, `onboarding.md`, `billing.md`, `architecture.md`, `operator-runbook.md`, and `ui-scheme.md`.

## While you work

- Run `bash platform/tests/git_roundtrip.sh` after every Platform change. Keep it green.

## Where the rules are

All in [docs/engineering-strategy.md](../docs/engineering-strategy.md) unless noted.

| Topic                                                            | Canonical section                                                                    |
| ---------------------------------------------------------------- | ------------------------------------------------------------------------------------ |
| Platform's plan groups                                           | Section 5 introduction                                                               |
| Platform as Melt's first customer, and where reusable code goes  | Section 1, and "Ownership and where a change goes" in section 3                      |
| Gaps in another product, and never copying a sibling's stub      | Item 2 of "The contribution rule, reconciled" in section 3                           |
| When an identity may be called CCSD-backed                       | Stage 2 in section 5, section 8, and the status of [onboarding.md](docs/onboarding.md) |
| Platform is closed source, unpublished, and nothing depends on it | "Licensing" in section 3, and [LICENSE.md](../LICENSE.md)                            |
