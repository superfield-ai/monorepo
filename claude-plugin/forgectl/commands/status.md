---
description: Show forgectl status — features, groups, and what's ready to work on
---

Resolve the binary: use `fctl` if it's on `PATH`, otherwise `forgectl`.

Run `<bin> status-summary` and `<bin> show-ready`, then present a concise summary: overall done/ready counts, group completion, and the list of ready features with their risk. If nothing is ready, run `<bin> idle-work` to explain what's blocking progress instead of just reporting an empty list.

If there's no `.forgectl.db` in the repo, say so plainly and stop — don't guess at project status from other sources.
