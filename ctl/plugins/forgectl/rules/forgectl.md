# forgectl repository rules

Use forgectl as the source of truth for planned work. Read `show-plan` before
selecting work, keep one worker per claimed feature and worktree, record branch
and CI checkpoints with forgectl, and merge through `merge-feature` only after
`check-merge-ready` reports ready.

Do not use GitHub issues or pull requests as a second planning system. Do not
self-grant capabilities after a refusal. A worker must never merge another
feature or rewrite the plan.
