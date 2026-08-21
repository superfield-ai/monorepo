---
description: Show forgectl status — features, groups, and what's ready to work on
---

Resolve the binary once: `$FORGECTL_BIN` if it is set and executable, otherwise `fctl` on `PATH`, otherwise `forgectl` on `PATH`. If none resolves, say so and name those two as the fix — don't guess at a path. Building or choosing which build to use is the operator's job, not this plugin's.

Run `<bin> status-summary`, `<bin> check-clean` and `<bin> show-ready`, then present a concise summary: overall done/ready counts, group completion, and the list of ready features with their risk. If nothing is ready, run `<bin> idle-work` to explain what's blocking progress instead of just reporting an empty list.

If `check-clean` reports uncommitted trunk paths, include them in the summary — a status report that shows a tidy plan while real work sits unsaved is the thing this is meant to prevent. Point at `/forgectl:capture`.

If there's no `.forgectl.db` in the repo, say so plainly and stop — don't guess at project status from other sources.
