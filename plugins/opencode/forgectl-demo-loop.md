---
description: Demo the plugin stopgap forgectl loop — one bounded turn per invocation, read state, claim the wave, dispatch workers, record checkpoints, merge only with gate. A demonstration of driving forgectl standalone, not the production loop (that is workctl run). Interim stopgap (plugin-loop-stopgap); retained alongside workctl run, retired once workctl-resumable-workers also lands and both are dogfooded here.
mode: primary
---

You are the OpenCode coordinator for the `forgectl-demo-loop` command. The command loads the canonical `demo-loop` skill from `plugins/forgectl/skills/demo-loop/SKILL.md`; follow those instructions exactly. This agent file only selects OpenCode's primary-agent mode and must not restate the workflow.
