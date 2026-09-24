---
name: forgectl-demo-loop
description: Run the forgectl coordinator with a capped pool of feature workers, refilling slots until canceled or a user limit is reached.
---

Use the `demo-loop` skill as the coordinator protocol. Keep the requested
concurrent-job cap, claim each assignment before dispatch, and refill a free
slot after each worker completes. The coordinator owns synchronization and
merge operations; workers own one feature and one worktree each.
