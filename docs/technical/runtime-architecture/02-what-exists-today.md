# 2. What exists today

The design starts from code that runs, not from a blank page. This baseline was checked against the 23 October 2026 review snapshot. It distinguishes existing components from the extended contracts proposed in the later chapters.

## melt-runtime

- A working launcher of about 15k lines in `melt/crates/melt-runtime`. Three tiers: root, rootless (user namespace with `newuidmap` and `newgidmap`), and unprivileged (Landlock, seccomp, a ptrace path supervisor, no namespaces).
- Its own OCI image layout store and a distribution client. Pull by digest only. Every blob hashed on read.
- A default seccomp filter, Docker's default capability set, `close_range` of inherited descriptors, a read-only root, and a child that allocates nothing between `clone` and `execve`.
- Lifecycle spans and cgroup gauges through `anomaly` (`usage.rs`, `telemetry.rs`).
- Used by `melt deploy`, `testpg`, `testmail`, and Platform's deploy tests. CI runs it on the unprivileged tier as uid 1003 with no grant.
- Design: `melt/docs/design/runtime.md` and `runtime-unprivileged.md`.

## fastenv

- About 24k lines in `crates/fastenv`. The pre-redesign product: Firecracker per project, `crun` or `youki` per task, copy-on-write workspace forks, a deployment tier.
- The redesign (`crates/fastenv/docs/redesign-architecture.md`) runs jobs through `fastenv-ns`, a static binary at a root-owned path under an AppArmor profile that allows user namespaces. That is the host grant (OD-5, 19 October 2026).
- Claim I-5: a seccomp denylist forbids `mount`, `unshare`, `setns`, `bpf`, and every `CLONE_NEW*` inside a job. A job cannot create a namespace. That is an isolation claim, not a gap. Defeat runs 5 and 5a are pending.
- The implemented service seam (`crates/fastenv/src/service.rs`, documented in `service-seam.md`) has JSON-line operations `fork`, `exec`, `diff`, and `du` for supported agent CLI images. It does not provide the general-service lifecycle, durable operations/events, grants, health/log streams, or declared endpoint policy designed here.
- Job telemetry: one OTLP span per step through `anomaly`, scrubbed, with `TRACEPARENT` passed into the job (`crates/fastenv/src/telemetry.rs`).
- Firecracker exists as a boot smoke test and a `doctor` check. There is no VM lifecycle.
- The older redesign excludes agent-sandbox replacement and VM boundaries and keeps Melt separate (M-1 to M-4). The confirmed general-runtime direction supersedes separate launcher ownership; agent migration is allowed only after CI parity, with Docker the default until then (chapter 10).

## ctl

- Agents and CI run on Docker. `ctl/docs/architecture.md`, "Why Docker only".
- A CI backend seam already exists: `forge_sandbox::backend` picks one declared backend, `docker` or `fastenv`, with no fallback. The `fastenv` arm refuses; the existing workspace seam does not supply the general CI lifecycle and authority contract required by that backend.
- `nested_containers` is a per-step capability that makes a Docker sandbox `--privileged`.
- `ctl/crates/oci` is the node registry: a content-addressed blob store with access rules, served pull-only and digest-only on loopback by flowd.
- flowd is the one daemon that holds secret plaintext and the docker socket, under its own uid.

## CCSD

<!-- SCOUT(ccsd-key-store-quota-delete-and-durability) DOC: add `KeyDelete` and the per-UID quota to the list below; state whether keys survive a daemon restart sealed at rest, or that they live in memory only. -->

- Implemented protocol and core operations include `Ping`, `KeyCreate`, `KeyInspect`, and `KeySign` (`ccsd/crates/protocol`, `ccsd/crates/core/src/keys.rs`), with local peer identity. Workload leases, execution proxies, activation binding, provider adapters and container-log monitoring are not established by those key operations.
- P10 rules that an agent sandbox gets only opaque session handles, and that no real key enters agent-visible files or process inputs.
- The PRD excludes container logs from leak monitoring until a source adapter exists.

## anomaly

- A library every emitter links. `anomaly::conventions` holds every span, attribute, and metric name. `check_span` and `check_log` verify conformance.
- The OTLP receiver is HTTP over TCP through `tiny_http`. It lives in `anomaly`. `melt-collector` serves it from Melt's Postgres.

## melt-queue and melt-worker

- `melt-queue`: one Postgres table, claim tokens, heartbeats, a sweep, and a `LISTEN` channel per agent type.
- `melt-worker`: polls the claim API with bounded concurrency, spawns in array form, drains on `SIGTERM`, refuses database env vars, and delivers secrets through files only. The queue API has `LISTEN`, but the worker currently sleeps between empty claims. Worker registration, notification delivery, atomic drain admission and handler cancellation need implementation.

## What this means for the design

- Existing Melt launcher code is reusable, but its root tier, host networking, user mappings and recovery assumptions must be reconciled with the target profile before migration. Moving its source and tests alone does not prove the new service boundary.
- Extending fastenv needs a versioned authority and recovery contract, not just additional command names. The operation model is in chapter 4.
- Payload namespace creation is forbidden by FastEnv's isolation claim (I-5, RL-1..9). The confirmed owner requirement specifies native recursive containment and independent enforcement; sibling placement is explicitly distinct and never satisfies native nesting acceptance. Engineering mechanism feasibility is left to the bounded prototype.
- CI proves only tiers that need no grant. Grant-tier evidence comes from a developer host and counts as advisory.
- CCSD key operations exist; its runtime lease/proxy integration and Firecracker lifecycle are planned. Credential-free and explicit file-mode applications can run without CCSD leases, but no proxy-only agent claim is available until that integration passes.
