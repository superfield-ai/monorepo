# fastenv-ext-ebpf disposition: unsupported, not approved

Status: **unsupported, not approved**. This document is a disposition record,
not an implementation plan and not operator approval. It closes the scouting
question in `fastenv-ebpf-extension-disposition`; it does not authorize a BPF
loader, an extension crate, or any host privilege.

Date: 27 October 2026.

Canonical documents:

- [prd.md](../prd.md) section 0.1 (RL-9, N-4, N-6, N-7, N-8) and section 0.2.
- [architecture.md](../architecture.md) section "eBPF".
- [rootless-design.md](../rootless-design.md).

Prior evidence:

- [guest-ebpf-findings.md](guest-ebpf-findings.md) (guest loader, CO-RE, Aya).
- [issue-72-findings.md](issue-72-findings.md) (host/guest boundary).

## 1. Question

The old core eBPF isolation feature is obsolete. This disposition decides
whether an optional `fastenv-ext-ebpf` monitoring extension has enough
incremental value, and enough of a supportable cost, to implement. It also
records what is true today: the extension is unsupported, and core does not
depend on it.

## 2. Current state

- fastenv core is rootless (RL-1 to RL-10). The only operator step is the host
  grant (OD-5).
- Core never loads a BPF program (N-4). No supported core path calls a BPF
  loader. `src/host_ebpf.rs` and `src/guest_ebpf.rs` are redesign-pending
  modules; only privileged harness tests call them, and they are not part of
  Stage 4 admission or CI.
- No `fastenv-ext-ebpf` crate exists, and no extension is selected by default
  (N-8).
- On the design host (uid 1003, kernel 6.8.0-146),
  `/proc/sys/kernel/unprivileged_bpf_disabled` is `2`, so an unprivileged
  caller receives `EPERM` from `bpf(2)`. [rootless-design.md](../rootless-design.md)
  records the same fact.
- The Firecracker quickstart guest kernel is 4.14.174, which lacks
  `CONFIG_DEBUG_INFO_BTF`; it cannot run CO-RE programs ([guest-ebpf-findings.md](guest-ebpf-findings.md)).

## 3. Threat and use-case matrix

The question is not whether eBPF can observe something. It is whether an
optional eBPF plane adds value that the supported rootless core and its
telemetry do not already provide, without becoming load-bearing.

| Use case                           | Supported today without BPF                                                                         | Proposed eBPF incremental value                                                           | Verdict                                                                    |
| ---------------------------------- | --------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------- | -------------------------------------------------------------------------- |
| Containment and isolation boundary | Host grant, user/mount/PID namespaces, cgroup v2, Landlock, seccomp; Firecracker is the VM boundary | None that strengthens the boundary. eBPF observes; it does not replace a namespace or VM. | Reject as a boundary. Core stays independent (N-4, N-6, PRD non-goals).    |
| Syscall policy and enforcement     | seccomp (VMM layer live; agent layer redesign-pending)                                              | BPF LSM can express richer hooks, but overlaps seccomp and needs `CAP_BPF` or root        | Not now. Extend seccomp first; any BPF form belongs to an optional tier.   |
| File-write audit                   | Run journal, structured telemetry, controlled artifact export                                       | Per-syscall file attribution inside an agent container                                    | Low value now. Overlaps telemetry; high event volume and a new data plane. |
| Network-flow attribution           | Project network policy, egress proxy, audited flow records                                          | Per-process flow attribution and kernel-side drops                                        | Not now. Extend proxy/audit first; no accepted customer gap is recorded.   |
| Process lineage and exec audit     | cgroup membership, journal, container lifecycle events                                              | Kernel tracepoints for exec and lineage                                                   | Low value now. Existing lifecycle records already name the container.      |
| Host-boundary escape detection     | Firecracker, jailer seccomp, rootless host grant, host telemetry                                    | Host-side kernel observation of Firecracker and its resources                             | Optional only. Needs host authority and must never be required by core.    |
| Tenant isolation enforcement       | One VM or explicit trust domain per project; no shared writable caches                              | None beyond the existing boundary                                                         | Reject. eBPF cannot be the tenant boundary.                                |

## 4. Incremental monitoring value

The only plausible incremental value is deeper per-syscall and per-flow
attribution for audit. That value overlaps the journal, telemetry, the egress
proxy, and seccomp. No customer outcome in the plan requires it, and no
recorded incident shows the existing records failing to answer the question.

The cheapest next step for any future attribution gap is to extend the
supported telemetry and journal records, not to add a second kernel-level data
plane with its own privilege, kernel-version matrix, and failure modes.

## 5. Rootless-core separation

- Core remains rootless and loads no BPF program (N-4).
- Any BPF work must live in an optional `fastenv-ext-ebpf` crate that a project
  turns on by name (RL-9, N-8). It is never the default and never required.
- Core admission and CI must pass with BPF unavailable, including
  `unprivileged_bpf_disabled=2`, no BTF, and the old quickstart guest kernel.
  That is the current state, and it must stay true.
- Host and guest BPF remain separate kernel-local planes if the extension is
  ever built; collapsing them is a PRD non-goal.

## 6. Toolchain cost

An implementation would add all of the following:

- A BPF build toolchain (clang/llvm BPF target or Aya's build path) and BPF
  object artifacts in the repository and in CI.
- Aya/`aya-bpf` crates and a `x86_64-unknown-linux-musl` target for the loader.
- A guest kernel of at least 5.7 with BTF, `CONFIG_BPF_LSM`,
  `CONFIG_CGROUP_BPF`, and `lsm=bpf` for the LSM hooks; the current quickstart
  kernel does not qualify.
- A privileged or specifically granted CI runner for load and attach tests.
- An ongoing kernel-version, verifier, and CO-RE relocation matrix.

That is a persistent maintenance and security surface for an optional feature
with no accepted customer requirement.

## 7. Required optional host authority

- Host programs require `bpf(2)` with `CAP_BPF` (Linux 5.8+) or
  `CAP_SYS_ADMIN`/root. The design host disables unprivileged BPF.
- Guest programs require a suitably configured guest kernel and the guest
  boot argument `lsm=bpf` for LSM hooks.
- The fastenv host grant (OD-5) does not currently carry BPF authority.
  Extending it is a separate operator decision and must never be implicit.

## 8. Recommendation

Do not implement `fastenv-ext-ebpf` now. Keep it unsupported. Retire or move
the two legacy in-core loader modules under a future extension spec; until
then they remain non-supported, redesign-pending code and are not evidence
that the extension exists.

If a concrete, recorded customer need appears, the extension requires a new
owning approved extension spec that covers:

- the exact use case and the accepted evidence it produces;
- the optional `fastenv-ext-ebpf` crate boundary and its opt-in switch;
- the host-authority and guest-kernel prerequisites;
- the failure mode when BPF is unavailable, which must remain a clean refusal
  by name for the extension and no effect on core;
- the defeated-boundary and defeat-run tests.

## 9. Unsupported status

Without an owning approved extension spec:

- no BPF loader is added to core;
- no BPF privilege is requested or granted;
- no core profile requires the extension;
- no default turns the extension on.

The proposal in this document, and the prior scouting evidence, are not
operator approval.

## 10. Verification without BPF

The supported path is verified with BPF unavailable:

- The design host runs as uid 1003 with
  `unprivileged_bpf_disabled=2`, so a rootless `bpf(2)` call fails.
- Core admission and CI do not call `HostControlPlane::load_host_ebpf_policy`
  or `GuestEbpfLoader`; those are reached only by privileged harness tests.
- The documentation conformance check asserts this disposition and the
  architecture link, so a future core dependency on the extension fails the
  gate instead of drifting silently.

## 11. Defeat run (contract review)

A core profile that requires `fastenv-ext-ebpf`, or a document that makes eBPF
the primary isolation boundary, is rejected by the contract:

- N-4: core never loads a BPF program.
- N-6: core never weakens isolation and has no weaker tier.
- N-7: no boundary claim without a test.
- N-8: an optional `fastenv-ext-*` tier is never the default.
- PRD section 6 non-goals: not the primary isolation boundary; host and guest
  planes are never collapsed.
- RL-9: a privileged feature is replaced by a rootless mechanism or moved to
  an optional `fastenv-ext-*` crate.

Executed defeat check: `scripts/check-doc-conformance.sh` asserts this
disposition's unsupported status and the architecture link, and
`tests/doc-conformance-selftest.sh` plants both regressions (a core profile
requiring the extension, and a sentence making eBPF the primary boundary) and
fails when the check accepts them.
