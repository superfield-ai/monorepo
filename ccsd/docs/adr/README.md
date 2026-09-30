# CCSD architecture decision records

These records are **proposed implementation decisions**, not evidence of implemented behavior or independent security approval. They supply the missing specifications identified by the September review. Validation gates remain open until recorded with reproducible evidence.

| ADR | Decision | Status | Validation owner milestone |
|---|---|---|---|
| [0001](0001-approval-protocol.md) | Approval bytes, replay, enrollment, and quorum | Proposed | M3 |
| [0002](0002-derivative-credentials.md) | Provider contract, actual expiry, and trusted broker | Proposed | M2 / M3 |
| [0003](0003-remote-identity.md) | SPIFFE gateway and single-core ownership | Proposed | M5 |
| [0004](0004-policy.md) | Typed policy, matching, budgets, and updates | Proposed | M1 / M3 |
| [0005](0005-sealing-and-recovery.md) | Backend contract, shared custody, restore | Proposed | M1 / M3 / M5 |
| [0006](0006-monitoring.md) | Source adapters, cursors, backpressure, response | Proposed | M4 |
| [0007](0007-rotation-and-releases.md) | Rotation states and release verification | Proposed | M4 / M5 / M6 |

All current records are dated 2026-09-28. Milestones are defined in [plan.md](../plan.md). Cross-platform limitations are owned by [DESIGN.md](../DESIGN.md), not a second conflicting ADR 0004. Old references to a nonexistent ADR 0011 are replaced by ADR 0006.

## Process

Use the [template](template.md) for cross-component protocols, schemas, dependency choices, trust boundaries, and operational ceremonies. Record alternatives, consequences, and executable validation. Proposed decisions guide implementation but cannot be described as validated security controls. Move to Accepted only after maintainer review and recorded disposition of required design validation; list remaining implementation/release gates explicitly. A superseding decision links both records and updates PRD/architecture/security design as needed.

Local implementation choices belong in code contracts with links to the owning requirement. ADR acceptance does not imply milestone completion, and milestone completion requires executable evidence.
