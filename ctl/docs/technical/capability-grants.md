# Capability grants: options for replacing self-settable `$FORGECTL_CAPS`

> **Update, 4 November 2026.** The `spec`, `plan` and `replan` families this
> record leaves on `$FORGECTL_CAPS` were removed too (owner decision,
> `docs/engineering-strategy.md` "Capabilities" at the repository root):
> forgectl gates no plan edit now. The options weighed below are the
> starting point for any future gate for forgectl agents.
>
> **Kept as a decision record.** The behaviour it describes is superseded by
> [`daemon.md`](daemon.md) §2, §5.2, §7 and §10, which are the definitive
> specification of the flowd gate authority that shipped. See the
> [documentation index](../README.md) for the full owner map.

**Status: decided and implemented.** Option 3 (flowd as the boundary) was
selected and built as `flowd-gate-authority`, on the daemon
`flowd-bound-scaffold`/`flowd-switch-run-executor` already stood up for the
`run_step` half of flowd's protocol. [`daemon.md`](daemon.md) §2, §5.2, §7
and §10 are the definitive,
current specification of what actually shipped — this document is kept as
the record of *why* Option 3 was chosen over 1 and 2, not as a description
of the present system; where the two disagree, `daemon.md` wins. The
research below (all three options, their tradeoffs, the decision this
document originally deferred) is otherwise unedited. Companions: the
handoff note this
document continues (the original problem framing, restated in full under
[Problem statement](#problem-statement) below; the note itself was deleted
from the repo root on 2026-09-03 once the decision was taken — history:
`git show 5fce823:next_agent.md`), [`flowd.md`](flowd.md) (the
capability/secret model this document repeatedly checks itself against),
and [`universal-isolation.md`](universal-isolation.md) (the confinement
model that answers a structurally similar question for a different
surface).

## Problem statement

`forgectl`'s capability gate (`spec`, `plan`, `replan`, `gate`, documented in
[`architecture.md`](../architecture.md) under *Capabilities*) exists to stop
an agent working one feature from reshaping the plan or declaring its own
work mergeable. The mechanism, `parse_caps` in
`src/fragments/capabilities.rs:88-121`, reads `$FORGECTL_CAPS` from the
calling process's own environment. Any process invoking `forgectl` — a
human's shell, a script, or an autonomous agent with Bash access — sets
`FORGECTL_CAPS=all` (or `=gate`, `=replan`) on the command it runs and the
gate grants it, no questions asked. `architecture.md` already says this
plainly: *"This is a guardrail, not a security boundary. Any caller that can
set its own environment can grant itself `replan`."* The
`forgectl-workflow` skill's stated rule — an agent that hits the gate writes
up the commands and hands them to the operator rather than granting itself
the capability — is etiquette an agent chooses to follow, not something the
gate enforces.

One legitimate caller already sets it programmatically:
`workctl/src/governance.rs:388-401`, `merge_feature`, does
`.env("FORGECTL_CAPS", "gate")` on the one subprocess it spawns to run
`merge-feature`, because workctl's own unattended merge loop is "the
orchestrator the capability model calls 'an agent'" and would otherwise fail
every merge under the unset default (`spec,plan` only). **Any redesign has
to keep a path open for this call to keep working without a human in the
loop for each merge** — see [Constraint 1](#the-two-operator-constraints)
below; workctl's is the case the constraint is written for, not an exception
to it.

### The two operator constraints

Both stated directly by the operator, both firm:

1. **The human sets permission once, out of band, then is out of the
   loop.** No per-action confirmation prompt, no approval queue to clear,
   works unattended under a fully autonomous continuous loop (`forgectl
   loop`, `workctl`'s own merge governance). Any option that reintroduces a
   human-in-the-loop step for every gated action fails this constraint by
   definition — see [Alternatives rejected outright](#alternatives-considered-and-rejected-outright).
2. **No purely local secret is actually hidden from a co-resident agent
   with full shell access.** In this project's normal operating mode the
   agent driving `forgectl` runs as the *same OS user* as the operator —
   this document was itself produced by such an agent. Whatever forgectl
   can read to check a grant, the agent's own shell can also read and copy.
   Renaming `FORGECTL_CAPS` to `FORGECTL_TOKEN` and reading a file instead
   of an env var does not close the hole; it moves it. The realistic goal
   is not "cryptographically unforgeable against a co-resident agent" —
   that needs a different trust boundary entirely (a separate process
   identity, a daemon that authenticates by something other than "what the
   caller claims") — it is raising the cost and visibility of
   self-escalation: turning a memoryless one-liner into a deliberate,
   scoped, time-boxed, attributable act.

Read together, these constraints rule out anything that adds a human
click per grant use (constraint 1) and anything sold as making
self-escalation impossible rather than costlier and more visible
(constraint 2). Every option below is graded against both.

## Options

Each option states what it stops, what it does **not** stop, roughly how
much work it is and where it would live, and whether it is buildable inside
`forgectl` today or depends on a `flowd`-shaped process boundary that does
not exist yet.

### Option 1 — Scoped, time-boxed grant file plus a local audit log

The direct implementation of the sketch in the original handoff note. The operator
writes a grant record, once, outside the repo (a new section in
`~/.config/forgectl/config.yaml`, alongside the existing
`capability_grants`/`network_grants` config `flowd.md` describes, or a
sibling file) naming a capability, an expiry (`expires_at`, mirroring the
4-hour claim lease's own model of a grant that lapses on its own), and
optionally a scope (a specific feature id, a specific command). `parse_caps`
gains a second source: it still reads `$FORGECTL_CAPS` for the unattended
callers that need it (workctl's `merge-feature` call, see the constraint
above), but a grant sourced from the file is also checked for expiry before
being honored, and every check that grants something *beyond* the unset
default (`spec`, `plan`) appends one line — timestamp, caller id, command,
capability, source (env var or grant file) — to a local, forgectl-owned
audit log (`~/.local/state/forgectl/cap-audit.jsonl`, the same directory
class `ci-cost-accounting.md`'s node-local records already use).

**What it stops:** a careless one-line `FORGECTL_CAPS=all` becomes a
deliberate act of writing a scoped, expiring record to a config file
instead of exporting a var inline — a real increase in friction and
greppability, the same "explicit act instead of an accident" `git push
--force-with-lease` reasoning `architecture.md` already applies to the
existing gate. A grant that outlives its purpose expires on its own instead
of lingering in a shell's exported environment or a script nobody
remembers to clean up. A `gate` action taken under a file-sourced grant is
attributable after the fact — who, when, what command, under which grant —
where today's `$FORGECTL_CAPS=all` leaves no trace beyond whatever shell
history happens to survive.

**What it does not stop:** an agent that deliberately decides to write
its own entry into the grant file, or to keep exporting `$FORGECTL_CAPS`
directly (which this option leaves untouched, precisely because workctl's
own legitimate caller needs it). The audit log is a plain local file
writable by the same OS user running forgectl — nothing here makes it
tamper-evident against a determined co-resident agent; it raises the cost
of quiet self-escalation, it does not remove the capability to do it. This
option does not touch `$FORGECTL_CAPS` itself, so a caller that already
knows the env-var path is exactly as unconstrained as today unless a later
change also narrows or removes that path (out of scope here — see
[Alternatives rejected outright](#alternatives-considered-and-rejected-outright)
for why simply removing it isn't free).

**Where it lives / effort:** `src/fragments/capabilities.rs` (`parse_caps`,
`check_capability`), a small new module for reading/writing the grant file
and audit log, in the same crate. No new crate, no new process. Comparable
in size to `ci-cost-accounting.md`'s node-local measurement work — a file
format, a reader, a writer, and tests for expiry and audit-append. This is
**buildable inside forgectl today**, with no dependency on `flowd` or any
other unbuilt infrastructure.

### Option 2 — Single-use grant token recorded in the plan store

A stronger variant of Option 1. Instead of a config-file record checked by
expiry, the operator (or workctl's own governance loop, for its one
legitimate call) issues a single-use grant token — a short id, tied to one
capability and, optionally, one feature — through a small `forgectl
grant-issue` command that writes the pending grant as a record in the plan
store itself (the same git-backed store `claim`/`release-claim` already
write to). The caller redeems it once (`FORGECTL_CAPS` still names the
capability, but the invocation also carries `--grant <token>`); redemption
consumes the record in the same commit that runs the gated action, so the
plan store's own git history — not a flat local log — is the audit trail,
and a used token cannot be replayed.

**What it stops:** everything Option 1 stops, plus two things Option 1
only partially addresses. First, a *lingering* grant is structurally
impossible rather than merely time-boxed: a token is spent on first use,
full stop, so there is no window where an old grant is still sitting around
valid. Second, because the record lives in the plan store's git history
rather than a plain local file, tampering with the audit trail (deleting or
rewriting a used-grant record to hide it) means rewriting a git history
that `sync-branch`/peer nodes in the multimaster design may already have a
copy of — a real increase in the cost of covering tracks, not just a
friction increase, though see below for its limit.

**What it does not stop:** the same co-resident-agent caveat as Option 1,
one layer up: an agent with full shell access can still run `forgectl
grant-issue` itself — nothing here authenticates the caller as "the
operator" versus "an agent acting on the operator's behalf," because
(per Constraint 2) nothing local can. What this option actually buys over
Option 1 is that self-issuing a grant is a second, distinctly-logged,
plan-store-committed act, separate from spending it — two greppable events
instead of one, and a history that is harder to quietly edit after the
fact because it may already be replicated to peers. It is still not
tamper-*proof*: a lone node with no peers synced yet can rewrite its own
local plan-store history same as any git repo.

**Where it lives / effort:** larger than Option 1 — a new `grant-issue`/
`grant-list` command pair (plausibly ungated, the same reasoning `Claim`/
`ReleaseClaim` are ungated: recording who holds what is not itself a
plan-reshaping act), a new record type in the plan store's schema, and
`check_capability` extended to consume a token atomically with the gated
action it authorizes. Comparable in shape to the existing claim-lease
machinery, which already solves "a grant record that must not be reusable
after it's spent or expired" for a different kind of grant. **Buildable
inside forgectl today** — it reuses the plan store forgectl already has,
not anything `flowd`-shaped — but is meaningfully more implementation and
review effort than Option 1 for a narrower additional guarantee (single-use
plus harder-to-edit history, not a stronger trust boundary).

### Option 3 — Daemon-mediated capability check, once a process boundary exists

`flowd.md` proposes a sealed resolution step (`resolve_bound`, in
`crates/core/src/bound.rs`) that a step's container capability and secret
requests must pass through, enforced by a process (forgectl's own `ci-exec`
/ `ci-worker`) reading operator-only config the requesting step cannot
write. That is a *different* trust boundary than the one this document is
about: `flowd.md`'s `resolve_bound` defends a container a step runs
*inside*, against the step's own committed, untrusted-author request — the
container is a real process/namespace boundary, so a grant an operator
writes to node-local config is genuinely unreachable from inside the
confined step. `$FORGECTL_CAPS`'s caller is not confined at all; it is the
same host process, same OS user, same shell as the operator's own. `flowd.md`
says this explicitly, in its own alternatives table: *"Reuse `FORGECTL_CAPS`
… for secret/capability grants — already rejected for capabilities, for a
reason that applies identically to secrets: that gate reads the current
process's own environment, reachable by a step running inside the very
container it's meant to bound. Never reconsidered."* — and its Non-goals
list states outright: *"No change to `FORGECTL_CAPS` or workctl's
`merge-feature` self-grant — unrelated gate, untouched."* **`flowd.md` as
written today does not propose to solve this problem, and does not claim
to.**

What Option 3 actually is, then, is speculative: *if* something
`flowd`-shaped ever grows past step confinement into a real process
boundary between "the agent's shell" and "the thing that decides whether a
`forgectl` invocation gets `gate`" — a daemon reached over a socket, say,
that authenticates a caller by something the caller cannot forge from its
own shell (a peer credential on a unix socket, a per-session capability
handed out by a supervisor that spawned the agent and holds a boundary the
agent doesn't) — then the CLI's `spec`/`plan`/`replan`/`gate` check could
move from "read an env var I trust the caller to have set honestly" to
"ask a process that isn't the caller." That is precisely the "separate
process identity, a daemon that authenticates by something other than what
the caller claims" move the original handoff note already named as the one way past
Constraint 2 — and precisely why it also called that "bigger changes than
this handoff scopes."

**What it stops:** in principle, the thing Options 1 and 2 cannot —
self-escalation by an agent that has decided to go looking, because the
grant decision would no longer be answerable from inside the agent's own
process/environment. This is the only option on this list that could ever
be a real boundary rather than a guardrail.

**What it does not stop:** nothing, in principle, if built correctly — but
it inherits every open risk `flowd.md` already lists honestly for its own,
narrower scope (no fleet-wide grant visibility, no revocation-everywhere,
open questions about what such a daemon authenticates against at all), and
it is not designed. There is no daemon today, `flowd.md`'s own explicit
non-goal is "no new process, listener, socket" for the problem it *does*
scope, and extending its job description to cover the CLI gate is a
decision nobody has made. Treat "it stops determined self-escalation" as a
property a future, unbuilt, unreviewed design might have, not a property
this document is claiming today.

**Where it lives / effort:** not buildable now. Blocked on two separate
things happening, neither of which this document decides: (a) some
`flowd`-shaped process boundary existing at all — `flowd.md` is itself
"proposed, not yet adopted," and even once adopted its phased migration
path (steps 1-5) never adds a listener or socket, by design — and (b) a
future decision to extend that boundary's job past step confinement to
also cover the forgectl CLI capability gate, which is new scope `flowd.md`
does not currently claim and this document is not proposing on its
behalf.

## CLI-local vs. flowd-dependent, summarized

| Option | Buildable today | Depends on |
|---|---|---|
| 1 — scoped/expiring grant file + local audit log | Yes | Nothing beyond forgectl itself |
| 2 — single-use grant token in the plan store | Yes | Nothing beyond forgectl's existing plan store |
| 3 — daemon-mediated check | No | `flowd` (or something like it) existing as a real process boundary, *and* a separate decision to extend its scope to the CLI gate, which `flowd.md` explicitly disclaims today |

Options 1 and 2 are guardrails, openly: they raise the cost and visibility
of self-escalation without pretending to make it impossible, consistent
with Constraint 2 and with how `architecture.md` already describes the
existing gate. Option 3 is the only one that could become a real boundary,
and it is the only one this document cannot hand the operator a scoped
estimate for, because it does not yet have a design to estimate — only a
dependency.

## Relationship to `flow-ci-container-capabilities`

`flow-ci-container-capabilities` already establishes a shape worth
matching where it applies: an operator-controlled allow-list, consulted
out of band, never a silent grant from committed or caller-supplied input,
with a refusal that names what was requested and how to grant it (see
`crates/core/src/container_capability.rs`'s refusal path and
`check_capability`'s own refusal message in `src/fragments/capabilities.rs`,
which already follows the same pattern: it names the command, the required
capability, what the caller holds, and the exact `FORGECTL_CAPS=` value
that would fix it).

Options 1 and 2 above deliberately reuse that *shape* — operator-side,
out-of-band, explicit, self-documenting refusals — without reusing
`flow-ci-container-capabilities`'s *mechanism*, and for the same reason
that feature's own module doc gives for not reusing `$FORGECTL_CAPS` in
the first place: *"the `FORGECTL_CAPS` pattern … is deliberately not
reused here: that gate is read from this same process's environment,
which is exactly the kind of self-settable control a step confined
*inside* a container must not be able to reach around."* Read the other
direction, the same sentence is the reason this document doesn't propose
reusing `flow-ci-container-capabilities`'s config-file allow-list verbatim
either: that mechanism's real strength is that it is consulted by code
running *outside* the boundary it protects (the host process deciding what
a container gets), enforced by a genuine process/namespace boundary
(Docker). Nothing in this document's problem has that boundary — the
`forgectl` invocation being gated *is* the host process, same OS user as
the operator, same as the thing that would read any allow-list file. So:
same lesson (operator-only, out-of-band, self-documenting refusal, never a
bare env var read at face value), deliberately separate mechanism and
separate config surface, because the two features defend genuinely
different trust boundaries and conflating them would overstate what either
one actually protects.

## Alternatives considered and rejected outright

So a future reader does not re-propose these:

- **Rename `$FORGECTL_CAPS` to `$FORGECTL_TOKEN` and read a file instead
  of an env var, with no other change.** Debunked directly in
  the original handoff note: under Constraint 2, whatever forgectl can read to check
  a grant, the co-resident agent's own shell can also read and copy. This
  moves the hole, it does not close it, and it buys nothing — no scoping,
  no expiry, no audit — that Option 1 doesn't already buy for comparable
  effort.
- **A per-action confirmation prompt or an approval queue the operator
  clears.** Directly violates Constraint 1 (the human is out of the loop
  after setting permission once). Ruled out regardless of how strong a
  boundary it would otherwise be.
- **A cryptographically signed or derived token, verified by forgectl,
  under the current same-OS-user trust model.** Sketched as a possibility
  in the original handoff note but not committed to, and worth naming why it adds
  little here: signing only defends against a party that cannot read the
  signing key or the signing process's output, and under Constraint 2
  neither is true of a co-resident full-shell agent — it can read
  whatever key or derivation process would produce the token the same way
  it can read a plain grant record. Without a process boundary (Option 3's
  actual prerequisite), cryptographic machinery adds implementation and
  audit surface without adding a real guarantee Option 1/2 don't already
  provide by a simpler route. Revisit only inside an Option-3-shaped
  design, where a real boundary makes the signature meaningful.
- **A standalone crate for the CLI capability gate, built ahead of any
  daemon existing.** `flowd.md`'s own alternatives table already rejected
  the equivalent move for container capabilities — a new crate whose first
  migration step is a verbatim port with no behavior change is a crate
  that wasn't earning a new compilation unit. The same reasoning applies
  here: nothing in Options 1 or 2 needs a new crate, and standing one up
  pre-emptively for a mechanism that might later move into a daemon is
  scope this document is not proposing.
- **Removing `$FORGECTL_CAPS` entirely, with no replacement path for
  workctl's `merge-feature` self-grant.** Not seriously considered: it
  would break the one legitimate unattended caller (`workctl/src/governance.rs:401`)
  this document is required to keep working, in exchange for closing a
  hole Constraint 2 already says can't be closed this way. Every option
  above keeps an explicit path for that call.

## Status / next step

**Decided 2026-09-03: Option 3.** The operator chose the daemon-mediated
check, and resolved its prerequisite by making `flowd` itself the per-node
daemon — see [`flowd.md`](flowd.md), *Revision: flowd is a daemon*. The
blocker described under Option 3 above ("there is no daemon today") is
therefore no longer true; the implementation is the `flowd-gate-authority`
feature, and the design it builds against is flowd.md's revision section
rather than anything added to this document. The text below is the original
undecided status, kept as written.

This document does not make the pick. It lays out three options — two
buildable inside forgectl today (Options 1 and 2), one that only becomes
buildable once a `flowd`-shaped process boundary exists *and* someone
decides to extend its scope to cover this problem (Option 3, not currently
in `flowd.md`'s scope) — and is deliberately silent on which one the
operator should choose or when. No implementation work against
`src/fragments/capabilities.rs`, `workctl/src/governance.rs`, or any other
source file should proceed on the strength of this document alone. The
next step is the operator's: pick an option (or ask for a fourth), and only
then should a feature be registered in the plan for it.
