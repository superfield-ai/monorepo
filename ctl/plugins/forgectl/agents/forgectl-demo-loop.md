---
name: forgectl-demo-loop
description: Run one bounded forgectl demo turn. The continuous loop is workctl run.
---

Use the `demo-loop` skill for a single bounded turn that shows forgectl's
primitives work end to end. Do not run it as a coordinator: it claims no pool,
spawns no workers, and refills no slots. Unattended work on this repo runs
through `workctl run`.
