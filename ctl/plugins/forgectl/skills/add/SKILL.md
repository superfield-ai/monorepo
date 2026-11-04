---
name: add
description: Add a new feature to forgectl, with a complete spec rather than a bare stub
---

Resolve the binary once: `$FORGECTL_BIN` if it is set and executable, otherwise `forgectl` on `PATH` — never a build under `<repo-root>/target/`, which is work in progress, not an installed release. `forgectl` used to also answer to a short name, `fctl`, now retired; an operator with an old `fctl` still on PATH, or `$FORGECTL_BIN` pointing at one, needs to reinstall so a `forgectl` binary exists at one of these positions instead. If none resolves, say so and name those as the fix — don't guess at a path. *Building* the binary is the operator's job, not this plugin's.

Creating a feature needs the `plan` capability, which is granted by default, and that includes `--parallel-safe` at creation. Placing it in the DAG afterwards (dependencies, parallel groups, `set-parallel-safe`) needs `replan` — see the `replan` skill.

1. **Get the id and problem.** The invoking request may carry both, one, or neither. A feature id must be unique — check `<bin> list-features` before choosing. If the problem statement is missing, ask; don't invent one from the id.
2. **Draft the spec before creating anything.** A feature added as a bare stub tends to stay a stub, and `<bin> audit-features` will flag it later. Decide, and say out loud what you decided:
   - `--kind` (`feature`, `dev-scout` or `chore` — these three and nothing else; `<bin> add-feature --help` lists them too)
   - `--risk` 1-10
   - `--acceptance-criteria` — what must be observably true for this to be done
   - `--test-plan` — how each criterion gets verified
   - `--agent-handoff` — what an agent picking this up cold needs to know
   - `--touchpoints` / `--test-surfaces` — files and test areas you expect to be involved
   - `--parallel-safe <true|false>` — choose by Expand-Migrate-Contract (`ctl/docs/architecture.md`): additive Expand work that touches only its declared touchpoints is `true`; Migrate and Contract work that changes surfaces others use is `false`. Omitted, it is `false`, and `forgectl next` will then never run it beside other work
3. **Create it**: `<bin> add-feature <id> "<problem>" <branch-name>` plus the flags above. Branch names in this repo follow the existing convention — check `<bin> list-features` for the pattern in use rather than assuming one.
4. **Place it**: `<bin> group-add-feature <group> <id>` if it belongs to an existing group. Use `<bin> list-groups` to pick. If no group fits, say so and leave it ungrouped rather than inventing a group.
5. **Verify**: run `<bin> validate-feature <id>` and report what it says. If it reports missing metadata, fix it now — that's cheaper than discovering it at merge time.

Dependencies are deliberately **not** part of this command. Adding an edge is a re-plan, and it's gated separately: use the `replan` skill for that.
