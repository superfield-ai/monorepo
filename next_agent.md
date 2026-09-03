# Handoff: forgectl capability grants are self-settable

## Problem statement

`forgectl`'s capability gate (`spec`, `plan`, `replan`, `gate`) exists to stop
an agent working one feature from reshaping the plan or merging/reviewing
work on its own say-so. In practice it is not a security boundary — it is a
documented social convention that a well-behaved agent chooses not to
violate.

The mechanism: `parse_caps` in `src/fragments/capabilities.rs:88-121` reads
`std::env::var("FORGECTL_CAPS")` directly. Any process invoking `forgectl` —
a human's shell, a script, or an autonomous agent with Bash access — can set
`FORGECTL_CAPS=all` (or `=gate`, `=replan`) on the command it runs and the
gate grants it, no questions asked. `set-status`/`set-ci`/`set-review`/
`merge-feature`/`import --force`/the whole `replan` family are all one
env-var away from any caller. The `forgectl-workflow` skill tells agents "do
not set `$FORGECTL_CAPS` to get past a refusal... write up the exact
commands and hand them to the operator" (see
`plugins/common/skills/forgectl-workflow/SKILL.md`), and this session's
agents have in fact been following that — but it is etiquette, not
enforcement. Nothing stops a careless or compromised agent from just setting
the var itself.

One legitimate existing caller already sets it programmatically:
`workctl/src/governance.rs:401` does `.env("FORGECTL_CAPS", "gate")` when
driving its own merge flow. Any redesign has to keep a path open for a
trusted supervisor process to grant itself `gate` for its own merge step —
the goal is closing casual/accidental self-escalation by an
implementation-following agent, not breaking workctl's own governance loop.

**The hard constraint, from the operator directly:** the human must be out
of the loop except for setting the permission once. No per-action
confirmation prompt, no approval queue the human has to periodically clear,
no live human interaction during an autonomous run. Whatever grant mechanism
exists must be checkable and usable by a fully autonomous loop after being
set up once, out of band.

**The hard reality that constrains what's actually buildable:** in this
project's normal operating mode, the agent driving `forgectl` runs with full
shell access as the *same OS user* as the human operator (this Claude Code
session is a live example — it has unrestricted `Bash`). That means no
purely local secret — a token file, a config value, an env var under a
different name — is actually hidden from the agent: whatever forgectl can
read to check a grant, the agent's own shell can also read and copy. A
redesign that just renames `FORGECTL_CAPS` to `FORGECTL_TOKEN` and reads a
file instead of an env var does not close the hole; it moves it.

Given that, the realistic goal is not "cryptographically unforgeable
against a co-resident agent with full shell access" — that isn't achievable
without changing the trust boundary itself (a separate sandboxed agent
identity, a daemon that authenticates by something other than "what the
caller claims," etc., all bigger changes than this handoff scopes). The
realistic goal is: replace a one-line, memoryless, unscoped, unaudited
self-grant with something that is deliberate, time-boxed, scoped to
specific capabilities (or specific commands/feature ids), and logged —
so casual self-escalation stops being a one-liner, a stale grant expires on
its own the way the 4-hour claim lease already does, and any use of `gate`
is attributable after the fact even if a determined agent could still find
and use it.

**Related but distinct work already in the plan:** a background research
fork (this session) added `flow-ci-container-capabilities` — per-`FlowStep`/
`CiStep` container capability requests (network, docker args, image,
resource limits) needing an operator-controlled allow-list before a
committed flow/CI config can silently escalate what a *sandboxed build
step* gets. That is a sibling problem (untrusted config must not
self-elevate past a confinement policy) but a different layer: it is about
what a Docker container run by CI gets, not about which `forgectl` plan
commands a caller may run. Don't conflate the two features; do read that
one's spec (`forgectl show-feature flow-ci-container-capabilities`) for the
adjacent design precedent — its acceptance criteria already establish the
"operator-controlled allow-list, never silent grant, clear actionable
refusal naming what was requested and how to grant it" shape that this
capability-grant redesign should probably match.

## Prompt for the continuing research agent

You're picking up a design problem for `forgectl`'s CLI capability gate
(`spec`/`plan`/`replan`/`gate`), currently enforced by reading
`$FORGECTL_CAPS` from the process environment (`src/fragments/capabilities.rs`,
`parse_caps`). That's fully self-settable by whatever calls the binary —
effectively no enforcement — and the operator wants it replaced.

Two constraints from the operator, both firm:
1. The human sets permission once, out of band, then is out of the loop —
   no per-action prompt, no approval queue to clear, works under a fully
   autonomous continuous loop.
2. In this project's normal operating mode the calling agent has full shell
   access as the same OS user as the operator, so treat "hide a secret from
   the agent" as off the table — assume anything readable by forgectl is
   readable by the agent too, and design for raising the cost and
   visibility of self-escalation rather than making it impossible.

Do this:

1. Read `src/fragments/capabilities.rs` in full (not just the excerpt you
   may have inherited context about) and `plugins/common/skills/
   forgectl-workflow/SKILL.md`'s "Capabilities" section, so you have the
   exact current surface: which commands each capability gates, the exit
   codes, and the existing prose contract. Also read
   `workctl/src/governance.rs` around its `FORGECTL_CAPS` use, so any
   redesign has a concrete path for workctl's own legitimate self-grant to
   keep working.
2. Read `forgectl show-feature flow-ci-container-capabilities` for the
   adjacent, already-specced design precedent on operator-controlled
   allow-lists for a different but related escalation surface. Decide
   explicitly whether this new work should share a mechanism/crate with
   that feature or stay separate, and say why.
3. Work out 1-3 concrete, buildable mechanisms that satisfy both
   constraints above — e.g. (not prescriptive, this session sketched these
   but did not commit to one): a capability-scoped, time-boxed grant file
   the operator writes once outside the repo, with every grant's use
   appended to a local audit log forgectl itself writes; or a
   short-lived signed/derived token scheme; or something better you find.
   For each, write out plainly what it actually stops (a careless agent
   from casually escalating with a one-liner, a stale grant from lingering
   forever, an unattributed `gate` action from being untraceable) and what
   it does *not* stop (an agent that deliberately decides to find and reuse
   the grant), so nobody downstream mistakes this for a security boundary
   it isn't.
4. This is a security-sensitive design decision. Per the precedent already
   set on `flow-ci-container-capabilities`'s own agent handoff: do not
   pick a mechanism unilaterally and implement it. If one option is clearly
   best, write it up; if it's genuinely a close call, present the options
   plainly rather than defaulting to whichever is easiest to build.
5. Once there's a concrete direction (yours, or the operator's after you
   present options), register it properly in the plan: `forgectl
   add-feature <id> <problem> <branch>` plus `set-criteria`/`set-test-plan`/
   `set-touchpoints`/`set-handoff` (you hold `spec`+`plan` by default, no
   extra grant needed for that part) — don't hand-implement ahead of a plan
   entry, and don't touch `src/fragments/capabilities.rs` until the design
   itself is agreed, since a wrong turn here is exactly the kind of thing
   that's hard to notice after the fact.

Report back with: the mechanisms you considered and their real tradeoffs,
which one (if any) you're recommending and why, and whether you registered
a feature for it or are leaving that decision to the operator.
