# 2. What exists today

The design starts from code that runs, not from a blank page. Every line here was checked on 23 October 2026.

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
- The service seam (`crates/fastenv/docs/service-seam.md`) is a unix socket with JSON lines and four operations: `fork`, `exec`, `diff`, `du`. It starts only a supported agent CLI image. It has no long-lived service, health probe, logs, or network policy.
- Job telemetry: one OTLP span per step through `anomaly`, scrubbed, with `TRACEPARENT` passed into the job (`crates/fastenv/src/telemetry.rs`).
- Firecracker exists as a boot smoke test and a `doctor` check. There is no VM lifecycle.
- The redesign says fastenv is not the agent sandbox and not a VM boundary, and keeps melt's launcher separate (M-1 to M-4).

## ctl

- Agents and CI run on Docker. `ctl/docs/architecture.md`, "Why Docker only".
- A CI backend seam already exists: `forge_sandbox::backend` picks one declared backend, `docker` or `fastenv`, with no fallback. The `fastenv` arm always refuses, because no fastenv host service exists.
- `nested_containers` is a per-step capability that makes a Docker sandbox `--privileged`.
- `ctl/crates/oci` is the node registry: a content-addressed blob store with access rules, served pull-only and digest-only on loopback by flowd.
- flowd is the one daemon that holds secret plaintext and the docker socket, under its own uid.

## CCSD

- A design, a protocol crate, a peer-credential crate, and a core that answers `Ping` over a unix socket with a uid allow list. No leases, no execution guard, no provider adapters yet.
- P10 rules that an agent sandbox gets only opaque session handles, and that no real key enters agent-visible files or process inputs.
- The PRD excludes container logs from leak monitoring until a source adapter exists.

## anomaly

- A library every emitter links. `anomaly::conventions` holds every span, attribute, and metric name. `check_span` and `check_log` verify conformance.
- The OTLP receiver is HTTP over TCP through `tiny_http`. It lives in `anomaly`. `melt-collector` serves it from Melt's Postgres.

## melt-queue and melt-worker

- `melt-queue`: one Postgres table, claim tokens, heartbeats, a sweep, and a `LISTEN` channel per agent type.
- `melt-worker`: claims through the API with bounded concurrency, spawns in array form, drains on `SIGTERM`, refuses database env vars, and delivers secrets through files only.

## What this means for the design

- Most of fastenv's new launcher is a move, not a rewrite. The code is in `melt-runtime` and is tested.
- fastenv's seam needs eight new operations before Melt can run a service on it.
- Nesting is forbidden by fastenv's own isolation claim, so the design uses siblings.
- CI proves only tiers that need no grant. Grant-tier evidence comes from a developer host and counts as advisory.
- CCSD and Firecracker are design-stage. The runtime must work without them and get better when they arrive.
