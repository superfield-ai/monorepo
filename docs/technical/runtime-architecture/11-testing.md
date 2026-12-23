# 11. Acceptance evidence and efficiency measurements

## Test the advertised profile

The provider conformance suite is shared by Native, Docker and the transitional LocalProvider. Its library, journal-backed fixture, report and self-validation are implemented by `fastenv-runtime-conformance` (`crates/fastenv/src/conformance/`; results and the cases that still have no code are in `crates/fastenv/docs/service-seam.md`, "Conformance suite, as implemented"). The Native provider is `crates/fastenv/src/conformance/native.rs` (`fastenv-native-conformance-provider`): the version 1 wire client against a real throwaway server (`throwaway.rs`), with a grant-evidence receipt observed from that server's fastenv-ns. `native::admit` refuses a `Native` subject offered with no receipt, or with a receipt that does not re-verify against the launcher it names on the same boot, kernel and user; a hand-built `Native` subject is refused there. A developer-host run is never protected, so it never claims grant proof. The harness is the enrolled host controller and issues itself a token covering each request (`socket_grant::grant_covering`), so the gate's authorization of other principals is the `authorization-enrolled-principals` row, which runs other enrolled principals from processes of their own (`cases_identity.rs`, with `grant-isolation` and `image-admission-at-native-and-ci-backends`), and it injects no fault, so a case that needs one is not covered. `crates/fastenv/tests/native_conformance.rs` runs it at grant tier with `FASTENV_THROWAWAY_NS`. The optional Docker backend (`fastenv-docker-backend`, feature `docker`) runs the `local-app` profile against an in-memory engine and, where an engine answers, a real one; its report is `incomplete` because four required cases have no code, and it is never grant-tier proof (`crates/fastenv/docs/service-seam.md`, "Docker backend, as implemented"). Otherwise it has run against the fixture and `LocalProvider`. It selects an explicit provider/tier/profile and records the exact capability set and version. A refused required capability makes that profile unsupported; it does not count as a successful execution. Refusal tests pass separately when they deny unsupported requests before side effects.

No new behavior in these chapters is proven by this design revision. Existing tests establish only the implementation they actually run. Each feature must attach its own evidence and failure/defeat cases under the repository's testing rules.

| Scenario         | Positive and negative assertions                                                                                                                   |
| ---------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- |
| Authorization    | Enrolled caller succeeds within scope; unknown caller, wider child grant, expired grant, foreign incarnation and read-stream scope are denied      |
| Image admission  | Correct authorized repository/digest works; unauthorized warm-cache hit, tampered blob/tree, archive traversal and excessive expansion are refused |
| Lifecycle        | Create/prepare/activate/replace/remove preserve generations; changed request bodies and stale expected generations fail                            |
| Retry            | Drop replies around side effects; duplicate IDs return recorded state; an uncertain exec/signal never re-executes automatically                    |
| Activation       | App/pre-start cannot run before the barrier; forged, expired, consumed or wrong-incarnation receipt fails                                          |
| Recovery         | Kill caller/daemon at every durable boundary; account for processes, mounts, pins, volumes, sessions and reservations                              |
| Identity         | Verify host/image mappings, same-image-uid callers, PID/cgroup reuse, namespace-root refusal and inherited connections                             |
| Networking       | Complete worker/API/database/collector and ingress paths; deny undeclared addresses, peers, endpoints and telemetry destinations                   |
| Storage          | Fence exclusive writers; refuse unproven hard quota; remain able to inspect/stop under full disk and hostile writes                                |
| Limits           | Verify memory group OOM, CPU throttling, PID creation refusal, deadline cleanup, and observed-disk overshoot separately                            |
| Events/logs      | Persist cursors, replay duplicates, force retention gaps and rotation; no raw log leaks through public interfaces                                  |
| Credentials      | Deny raw files in P10 mode; invalidate on stale liveness/expiry; distinguish local denial and provider revocation                                  |
| Scheduling       | Fence overlapping controllers, count slow/prepared starts, atomically drain with claims racing the drain request                                   |
| Effects          | Lose completion after a durable effect and retry; prove effect-destination idempotency and stale-writer fencing where promised                     |
| Provider mapping | Assert only declared spans/capabilities; Docker network behavior cannot pass merely because the collector is reachable                             |
| Compatibility    | Run the actual testpg, Platform, CI and agent images/protocols before moving each consumer                                                         |

The identity test explicitly distinguishes a stolen opaque session handle, which must fail without its bound workload, from a deliberately transferred accepted control connection, which has the bounded capability semantics selected in chapter 9. Tests must not claim nontransferability if the protocol deliberately permits that delegation.

## Fault matrix

For create/reserve, prepare, credential bind, activate, entrypoint exec, health, effect, completion, drain, exit and cleanup, inject failure immediately before and after the durable intent/result boundaries. Exercise caller death, daemon death, watchdog death, host reboot, lost replies, duplicate events, event gaps, expired controller leases, disk exhaustion and unavailable CCSD/registry/collector.

For timed jobs, kill the serving process while the independent watchdog remains and prove deadline termination; then kill the watchdog and verify admission closes and the serving process reconciles/terminates affected jobs. A test losing all supervision cannot report a met deadline without an observed termination.

Each run records four reconciled inventories: live processes/cgroups, stored service operations, mounted/retained storage, and credential authorization state. An unknown outcome must remain unknown until supported evidence resolves it. A successful recovery must not create a second application incarnation, signal a reused PID, revive a denied session, or repeat an external effect under a new request ID.

CCSD tests cover lost exit events and the maximum 5-second liveness window, a proxy stream open during revocation, lease expiry without renewal, and conservative CCSD restart. File-mode tests report that copied credentials can survive unmount. Leak tests split attributable and encoded fixtures across chunks and rotations, then restart the monitor between incident write and cursor acknowledgment. Public output must be redacted while the incident and local denial remain durable.

The scheduler suite loses notifications during reconnect with `min: 0`, starts two controllers, stalls startup, races enqueue/claim with drain, and resumes a worker after its lease is lost. It verifies capacity bounds, bounded recovery polling, explicit forced-abandonment records, and the distinction between repeated task attempts and deduplicated effects.

## Defeat runs

A defeat run removes one enforcement mechanism in a controlled test fixture and demonstrates that the corresponding invariant detects the violation. It must not require making an actual host secret available.

| Mechanism removed               | Expected fixture failure                                                                                                                       |
| ------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------- |
| Host-hook refusal               | A delegated job writes a harmless marker outside its allowed paths                                                                             |
| Incarnation/generation check    | A stale stop can target a replacement; the suite detects it                                                                                    |
| Durable deduplication           | A lost-reply exec repeats its marker effect                                                                                                    |
| Controller fencing/reservations | Two controllers exceed one worker-type capacity bound                                                                                          |
| Effect-store idempotency        | Retry after lost completion creates a second durable business-effect fixture                                                                   |
| Activation receipt verification | Entry code uses an unbound or replayed session                                                                                                 |
| Registry reachability check     | A forbidden cached digest runs through the local path                                                                                          |
| Endpoint enforcement            | A worker reaches a canary destination outside its grant                                                                                        |
| Raw-log monitor ordering        | Redaction hides the planted credential and no incident is recorded                                                                             |
| I-5 seccomp restrictions        | A job creates a prohibited namespace; failure of this fixture must not be mistaken for proof of seccomp if another independent layer blocks it |

Keep separate positive controls for each test. For example a namespace test must establish that the host grants the setup capability before testing payload denial. A test whose prerequisites are unavailable reports not executed, not a passed refusal test.

## Where evidence comes from

CI currently runs as an unprivileged uid through the Docker proxy. It can supply evidence for its actual Docker/local capabilities, protocol/state-machine tests, and future approved trusted behavior. It cannot prove grant-tier namespace isolation by testing the trusted tier. The native core has no root profile to validate.

Grant-host, Firecracker, and host-grant-dependent tests run only where those prerequisites exist. Reports name the host, kernel, commit, provider, profile, tier, prerequisites, executed assertions and skipped cases. Under the engineering strategy, developer-host results are advisory. Advisory design/implementation work may merge with that label; protected production claims and a production cutover require the applicable release evidence. Named CI omissions must have owning features, and neither a default-provider switch nor a green docs gate erases them.

Protected grant runner evidence qualification (`runtime-grant-runner-provisioning`) requires inventorying the host profile and running receipt/host-grant canaries via `scripts/verify-runner-grant-profile.sh`. Positive controls verify that the installed launcher at `/usr/local/libexec/fastenv/fastenv-ns` executes with kernel AppArmor restriction and that receipt claims bind candidate OID, trunk OID, policy version, and install profile. Defeat runs verify that same-uid/developer evidence presented to a protected gate is rejected (`InstallProfileNotProtected`), candidate head mismatch is rejected (`SourceMismatch`), trunk mismatch is rejected (`TrunkMismatch`), and user-owned launchers are rejected (`fastenv-ns ownership: EPERM`). Privileged prerequisites are not self-granted: an unprovisioned host returns `BLOCKED` with operator setup steps.

## Benchmarks

Use a local monotonic observer for lifecycle durations and correlation with production telemetry. Cross-process queue latency uses one observing test coordinator or a defined common timestamp source; do not subtract unrelated monotonic clocks. Include failed starts and dropped telemetry in the denominator and report censoring/timeouts explicitly.

| Measure                    | Workload and report                                                                                                                     |
| -------------------------- | --------------------------------------------------------------------------------------------------------------------------------------- |
| Native launch              | Cached-image clone-to-exec; compare p50 under 300 ms and p99 under 1 s targets from chapter 1                                           |
| Prepare-to-ready           | Include resource admission, credential activation, application initialization and readiness                                             |
| Queue-to-first-useful-work | Include notification/poll recovery, capacity reservation, readiness and actual task start                                               |
| Cache conditions           | Separate cold image/unpack, cached layers, cold program, and already-warm worker                                                        |
| Concurrency                | Single start plus admitted concurrent starts under shared CPU/disk pressure                                                             |
| Idle                       | Worker and shared-controller CPU, resident memory, process/thread count, API requests, relay/monitor costs                              |
| Storage                    | Logical and physical bytes for ten services sharing layers; writable layers, raw/redacted logs, journal and volumes reported separately |
| Telemetry failure          | Queue bounds, dropped samples, bounded stop time, collector CPU/storage and sender overhead                                             |

Collect at least 1,000 successful attempts per latency condition plus failures, repeat on at least three runs, and publish sample size and uncertainty with percentiles. These are baseline experiments, not universal capacity guarantees. Measure power/energy only with a documented host method and workload boundary; until then energy efficiency is a hypothesis. The end-to-end budget test deliberately delays readiness and credentials while keeping exec fast; it must fail even when the launch-only budget passes.

## Measured baseline, 31 October 2026

Tier: advisory developer host. Commit `396afa10`, kernel 6.8.0-146-generic, three runs of 1000 attempts per condition (3000 per condition), `efficiency-bench --attempts 1000 --runs 3 --tier both --idle-ms 5000 --defeat`, wall time 135 s. The host load average was about 28 during the run, so every time is a loaded-host number. `host` is a real child process started by the developer uid. `grant_host` goes through the installed `fastenv-ns` with `FASTENV_HOST_GRANT=1`. Neither is a protected result. The harness is `crates/fastenv/src/bin/efficiency-bench.rs`, described under "Efficiency benchmark, as implemented" in `crates/fastenv/docs/service-seam.md`. Raw per-attempt records stay out of git.

All 18 conditions had 3000 successes, 0 failed and 0 censored attempts. Telemetry drops (bounded 256-row queue, deliberately slow sink) kept their attempts in the denominator: they are the `tdrop` column. Values are pooled p50 and p99 in microseconds with a bootstrap 95 percent interval. Sample size is 3000 successes per row.

| Tier       | Measure                    | Condition   | p50 (95% CI)        | p99 (95% CI)           | tdrop |
| ---------- | -------------------------- | ----------- | ------------------- | ---------------------- | ----- |
| host       | launch                     | warm        | 271 (267-275)       | 1605 (1037-2362)       | 0     |
| host       | launch                     | cold        | 378 (373-383)       | 3659 (3259-4250)       | 0     |
| host       | launch                     | concurrent8 | 415 (410-420)       | 3532 (3264-3748)       | 506   |
| host       | prepare-to-ready           | warm        | 15 (15-15)          | 38 (34-51)             | 1878  |
| host       | prepare-to-ready           | cold        | 403 (401-406)       | 726 (679-867)          | 0     |
| host       | prepare-to-ready           | concurrent8 | 921 (906-944)       | 4910 (4095-7164)       | 0     |
| host       | queue-to-first-useful-work | warm        | 21 (21-21)          | 39 (34-41)             | 1354  |
| host       | queue-to-first-useful-work | cold        | 393 (391-395)       | 560 (539-582)          | 0     |
| host       | queue-to-first-useful-work | concurrent8 | 994 (976-1012)      | 6058 (4209-8430)       | 0     |
| grant_host | launch                     | warm        | 1680 (1673-1687)    | 7432 (6649-8665)       | 0     |
| grant_host | launch                     | cold        | 1748 (1739-1758)    | 7070 (6323-8427)       | 0     |
| grant_host | launch                     | concurrent8 | 7629 (7484-7738)    | 22901 (21120-24782)    | 0     |
| grant_host | prepare-to-ready           | warm        | 19 (19-19)          | 35 (31-50)             | 1407  |
| grant_host | prepare-to-ready           | cold        | 3268 (3254-3286)    | 115519 (40305-173135)  | 0     |
| grant_host | prepare-to-ready           | concurrent8 | 11461 (11222-11731) | 38491 (35806-47952)    | 0     |
| grant_host | queue-to-first-useful-work | warm        | 40 (39-40)          | 84 (74-100)            | 395   |
| grant_host | queue-to-first-useful-work | cold        | 4223 (4092-4357)    | 155466 (106973-220212) | 0     |
| grant_host | queue-to-first-useful-work | concurrent8 | 14621 (14046-15063) | 490873 (448339-501269) | 0     |

Reading the numbers:

- **Launch against the proposed targets.** Every launch condition meets p50 under 300 ms and p99 under 1 s on both tiers. The launched program is a tiny fixture, so this is the floor of the exec path and says nothing about a real application image.
- **Full path against its proposed budget (p50 500 ms, p99 2 s, owner decision open).** Everything passes at the fixture tier because the credential and application stages are fixtures with no real work. The number is a floor, not a response-time claim.
- **Defeat run (host tier, 24 attempts).** With credentials and readiness delayed and exec fast, the launch-only SLO passed (p50 457 us, p99 1644 us) and the full-path SLO failed (p50 991921 us above 500000 us, p99 censored because 4 of 24 attempts failed). All 24 full-path attempts had dropped telemetry and still counted. The same defeat is a unit test in `efficiency::tests`.
- **Across-run spread.** The per-run p50 standard deviation is in the raw summary. It is 1.5 us to 6.2 ms depending on the row, and the concurrent grant-host rows are the least stable (loaded host).

Overhead:

- **Idle.** The harness plus one warm worker: host tier 2 processes, 5 threads, 13040 kB resident. Grant-host tier 2 processes, 5 threads, 14920 kB resident. CPU in the 5 s window is below the 10 ms `/proc` resolution (reported 0, not a claim of zero).
- **Storage, ten services sharing one 1 MiB layer (fixture tier).** Logical 12820480 bytes, physical 3383296 bytes, writable layers 655360, raw logs 163840, redacted logs 163840, journal 40960, volumes 1310720.
- **CPU per attempt** (process CPU over attempts): host launch 324 to 444 us, grant-host launch 1.8 to 3.2 ms. Full per-condition values are in the raw summary.
- **Energy: unproven.** No documented power method (no RAPL or meter workflow) exists for this host. Energy efficiency stays a hypothesis.

Not measured, and why:

- Cold image or unpack: no OCI image is unpacked and the page cache cannot be dropped without root. The cold condition is a fresh copy of the program.
- Real credential activation (CCSD), the Melt scheduler queue, and real application initialization: fixture stages stand in.
- Disk pressure: the concurrent condition adds CPU and process pressure only.
- Relay, monitor, API request and shared-controller idle costs: none of those run in this harness.
- Protected tier: not run and not required (decision of 31 October 2026). Nothing above is protected evidence.
- Quiet-host timings: the run shared the host with other jobs.
