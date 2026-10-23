# 11. Testing

## One conformance suite, two providers

`melt/crates/melt-runtime/tests/provider_conformance.rs` runs the same scenarios against `fastenv::Native` and `fastenv::Docker`, and against `LocalProvider` while it exists.

| Scenario            | Asserts                                                                                   |
| ------------------- | ----------------------------------------------------------------------------------------- |
| pull                | a digest lands, a tampered blob is refused before any file lands, a tag is refused        |
| start and health    | the service reaches `healthy`, the start span exists with `fastenv.start.duration`        |
| secret file and env | `/run/secrets/<name>` is present and read-only, no env beyond the named keys              |
| trace               | the program's span nests under the start span                                             |
| logs                | a read from an offset returns only new bytes, and a planted credential string is scrubbed |
| limit kill          | a process over `memory_bytes` or `pids` is stopped, and `events` names the limit          |
| stop grace          | `SIGTERM` first, `SIGKILL` after the grace, tmpfs gone after                              |
| adopt               | after the melt process restarts, `adopt` returns the running service with its tier        |
| refusal             | a field the provider cannot honour is refused by name, matching the table in chapter 5    |
| socket grant        | a caller outside its grant is refused by name                                             |

A scenario a provider refuses by name passes only if the refusal is the one chapter 5 lists.

## Where each tier is proven

CI runs as uid 1003 with no grant, through forgectl's docker API proxy. So CI proves the `trusted` tier and the Docker provider. The `grant` and `root` tiers are proven on a developer host with the grant, as the rootless tests are today. That evidence is advisory under "Rules that keep the loop honest" in `docs/engineering-strategy.md` section 4, until a granted CI host exists. Each feature's test plan says which tier its run covered, and the CI report records it in `ci/skips.tsv` by name.

## Scheduler tests

- Enqueue under `min: 0`. One container starts. The task completes once. The container stops after `idle_after`.
- Kill the scheduler mid-run. On restart it adopts the running replica and does not start a second.
- Flood the queue. Replicas never exceed `max`.
- Crash the worker three times. The type is marked degraded, and a fourth start waits the backoff.

## Defeat runs

Each is written into its feature's test plan and must fail before the fix is believed.

| Drop                                   | Must happen                                                                    |
| -------------------------------------- | ------------------------------------------------------------------------------ |
| the claim token                        | two replicas run one task twice                                                |
| the seccomp filter on the `grant` tier | a job creates a namespace                                                      |
| peer identity on the socket            | a worker starts a container through a stolen socket                            |
| the digest check                       | a tampered layer launches                                                      |
| the tier label                         | the `trusted` tier passes as `grant` and the conformance suite does not notice |
| the `NOTIFY` poll fallback             | a task enqueued during a reconnect waits forever                               |

## The efficiency bench

`cargo bench` in `crates/fastenv` measures, on each tier:

- cold start of a cached Rust image, p50 and p99 over 100 starts, read from `fastenv.start.duration`;
- processes held by a worker type at `min: 0` after `idle_after`;
- bytes on disk for ten services sharing a base image, against the sum of their layer sizes.

The targets in chapter 1 are confirmed or corrected by this bench. The bench's numbers go into the chapter, with the host and tier they came from.

## What CI cannot run, and who runs it instead

Firecracker tests, the `grant` tier, and anything that needs the AppArmor profile run on a developer host. Their results are recorded as advisory in the feature. `scripts/ci-gates.sh full` runs them when the host has the grant and skips them by name otherwise.
