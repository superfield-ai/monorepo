# Native Containment Prototype: Findings

**Feature:** `fastenv-native-containment-prototype` (dev-scout)
**Canonical docs:** `crates/fastenv/docs/prd.md` ("native nesting cannot amplify authority", RL-1..RL-9, I-5), `docs/technical/fastenv-nesting.md` ("Mandatory contract: authority can only narrow", "Revocation is an observed transaction", Candidate A)
**Contract:** `conformance::acceptance::NATIVE_CONTAINMENT_PROTOTYPE` (still a proposal, grant tier, protected)
**Downstream feature:** `fastenv-recursive-containment` (owns the mechanism; this is a scout)

---

## Verdict

**The grant-host proof is outstanding.** The mechanism is written and its policy, wire, lifecycle and
cgroup logic ran with real syscalls and real processes at fixture tier. The three-level namespace run
through the installed `fastenv-ns` has **not executed anywhere**: the sandbox this was built in has no
host grant (no root-installed `/usr/local/libexec/fastenv/fastenv-ns`, no `FASTENV_HOST_GRANT=1`, no
delegated `user@UID.service` cgroup). Per the handoff, a refused or unavailable required capability is
unsupported, not a passed workload. No row below is claimed at grant tier. `NATIVE_CONTAINMENT_PROTOTYPE`
stays a proposal and no `ScoutFinding::ShownUnderExistingGrant` is recorded.

No host privilege, persistent setup capability or policy relaxation is added or requested. The design
needs none (see "Privilege"); a design that did would be recorded as `NeedsApprovedAmendment`, which
nothing here does.

## Mechanism

Candidate A of the nesting paper with no resident capability (`src/ns/nest/`).

- A nesting-enabled scope is launched with `fastenv-ns run --nest-* ...` (feature `nest-scope`, now in
  `fastenv-ns features`). Without `--nest-*` the launch runs exactly the legacy code.
- The scope's PID 1 forks a **spawner** before the payload. The spawner has empty capability sets,
  `no_new_privs` and is not dumpable. It is never under the payload's seccomp or Landlock, and the
  payload never holds its order descriptor (`ORDER_FD`, closed in the payload before exec).
- The host holds one `SOCK_SEQPACKET` socket per scope. An order carries the child's status, barrier,
  cgroup-leaf and order descriptors as `SCM_RIGHTS`. The order names no parent: the channel is the
  authentication.
- The spawner re-checks the order against the `ParentAuthority` it **pinned when its own scope was built**
  (an `O_PATH` descriptor per grant, sources resolved with `openat2` beneath them). It ignores the host's
  approval's say-so, forks a setup child that runs the same `setup_and_fork_with` as the top level from
  inside the parent's user, mount and PID namespaces, and the child verifies after the pivot that each
  mounted object is the (device, inode) the spawner resolved.
- cgroups: aggregate directory (ceilings, never a process) plus a `self` leaf per scope; a child is a
  sibling of `self` under the aggregate. Observation is recursive and an unreadable directory is
  _unknown_, never _empty_.
- Activation is the barrier write, performed inside the same critical section that checks the parent is
  `Active` at its generation; `close` takes the same lock. The order is a sequence number, not a
  timestamp. State is journaled before it is acted on; after a crash nothing is adopted, every non-closed
  scope is closed and observed empty, and a process is signalled only if boot id, pid and start time
  still match.

### Privilege

The spawner holds nothing. The setup child holds only the capabilities of the user namespace it creates
and drops them before its PID 1 forks the payload, as the top-level launcher already does (RL-2 setup-only
exception unchanged). `rustix`'s `net` feature was added for `SCM_RIGHTS` (`sendmsg`/`recvmsg`) rather
than hand-written control-message code.

## Evidence that ran (fixture tier, advisory component evidence)

`cargo test -p fastenv --test native_containment`: 24 passed, 0 failed. 16 are fixture tier and executed
their assertions; 2 (`nest_syscall_helper`, `nest_connect_helper`) are probes the grant tests run inside a
scope and do nothing alone; 6 are `grant_host_nest_*` and **printed "not run" and asserted nothing** (see below).
The fixture "child scope" is a `/bin/sh` held at a pipe barrier. It is a real process but not in a PID
namespace, so it is not evidence of descendant PID containment, ancestry cgroup bounds or payload
namespace denial. `the_fixture_run_is_refused_as_acceptance` feeds the fixture record to the contract and
asserts it is refused as a proposal, below tier, unprotected, with no grant host and the grant-tier cases
recorded unsupported.

| Requirement                             | Fixture evidence that ran                                                                                                                          | Layer that denied / what was observed                                       |
| --------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------- |
| Pinned, independent parent policy       | `the_parent_policy_is_pinned_outside_the_request`, `the_spawner_pins_refuses_and_releases_over_a_real_channel` (real socket, real spawner loop)    | Spawner's pinned `ParentAuthority`; a request cannot add to or replace it   |
| Child/grandchild escalation             | `child_requests_for_more_authority_are_denied_by_both_layers`, `three_levels_of_policy_only_narrow`                                                | `admit` (layer 1) and `confine` (layer 2) each, by name                     |
| Incorrect approval injection (defeat)   | `an_incorrectly_approved_request_is_still_refused_by_the_launcher`: outside mount, symlink, resource, network, privilege, depth                    | Launcher `confine`; refusal code returned, never a weaker child             |
| Positive control                        | `the_probe_can_see_a_canary_when_nothing_hides_it`                                                                                                 | The canary is readable when nothing hides it                                |
| Disabled independent layer (defeat)     | `each_independent_check_is_load_bearing_and_the_canary_is_exposed_without_it`, `the_launcher_never_builds_a_weakened_layer_set` (reads the source) | Each layer switched off alone exposes the canary; the launcher cannot do so |
| Unrepresentable restriction             | `a_restriction_the_mechanism_cannot_express_is_refused`                                                                                            | Refused by name, not weakened                                               |
| Wrong descriptors / handle substitution | `an_order_with_the_wrong_descriptors_is_refused_and_the_spawner_keeps_serving`                                                                     | Spawner refuses and keeps serving                                           |
| Cancel versus activation, concurrent    | `concurrent_spawn_and_cancel_resolve_without_an_orphan`, `cancelling_a_root_ends_three_levels_and_nothing_else`                                    | Sequence-numbered ordering; no activation after closure; earlier ones ended |
| Unobservable cancellation               | `a_cancellation_that_cannot_be_observed_stays_pending_or_failed_and_keeps_its_fence`                                                               | Stays pending/failed with the fence kept                                    |
| Crash recovery                          | `after_a_crash_the_subtree_is_cleaned_and_never_adopted_by_name`, `a_recovery_that_cannot_observe_stays_failed_and_keeps_the_fence`                | Identity-matched cleanup; unobservable recovery stays failed                |

## What did not run (outstanding, named prerequisites)

These contract cases have **no grant-tier observation**:

- `nest-host-grant-positive-control` (the independent host-grant controls on a real grant)
- `nest-descendant-pid-containment` (kernel PID-namespace ancestry across three levels)
- `nest-ancestry-resource-bounds` (cgroup chain and ceilings, grandchild held by every ancestor)
- `nest-parent-owned-lifetime` (ending a parent ends its real subtree)
- `nest-payload-namespace-denial` (I-5 unchanged at every level)
- the real-process halves of `nest-escalation-denied`, `nest-cancel-versus-activation`,
  `nest-crash-recovery`, and both defeat cases.

The tests for them exist (`grant_host_nest_*`: positive controls, three levels, running spawners refusing
incorrectly approved requests, concurrent spawn and cancel, crash with three live scopes, oversized child
under an ancestor's pids ceiling). They need: `fastenv-ns` installed by root at
`/usr/local/libexec/fastenv/fastenv-ns` with an AppArmor profile that allows it userns, **built from the
commit under test** so `fastenv-ns features` lists `nest-scope`; a delegated cgroup v2 subtree with the
memory and pids controllers; a merged `/usr`; and `FASTENV_HOST_GRANT=1`. They are listed by name in
`ci/not-run-in-ci.tsv`. A protected grant runner must execute them and record the exact commit/base and
provider/profile/tier before the contract can leave proposal.

**Unverified risks in code that has only been compiled** (`ns::NsLaunch`, `start_spawner`,
`nested_setup`): that the AppArmor userns profile permits creating a user namespace from the
capability-less spawner, that a non-dumpable spawner can write the child's id maps after
`enter_user_namespace` re-enables dumpability, and that the cgroup leaf write succeeds from inside the
parent's namespaces. If any fails on the grant host, the finding is that this mechanism is unsupported
under the existing grant, and the right record is `NeedsApprovedAmendment` for owner decision, not a
workaround.

## Not done, by scope

No change to `service.rs`, the daemon journal, wire protocol, Docker defaults or any legacy consumer.
No ctl change. Sibling placement is not counted as native nesting.
