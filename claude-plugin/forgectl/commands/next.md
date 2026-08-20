---
description: Pick the next feature to work on via forgectl, or show details for a specific one
argument-hint: [feature-id]
---

Resolve the binary: use `fctl` if it's on `PATH`, otherwise `forgectl`.

If `$ARGUMENTS` is empty: run `<bin> select-next` and report the chosen feature (id, problem, risk) plus its plan position.

If `$ARGUMENTS` names a feature id: run `<bin> show-feature $ARGUMENTS` and `<bin> plan-position $ARGUMENTS` and report both — this is "show me this specific feature," not a fresh selection.

If forgectl reports nothing ready either way, run `<bin> idle-work` and explain what's blocking.
