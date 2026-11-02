# ctl and CI review

Baseline: `e9ff9464` (2026-11-02). Read-only implementation review; review documents are the only repository changes. Findings below concern the Docker compatibility proxy used by CI, even while the unattended development loop is paused.

> **First-pass record.** Severities and remedies below are the first pass. The [finding index](findings.md) and the [README](README.md) carry the verified priorities, dispositions and remediation order, graded against the canonical requirements. Where they differ, those win.

## CTL-01 — P1: Accepted proxy requests can create resources after teardown

**Status:** Confirmed control-flow defect; high confidence. The race has not been executed against a live Docker engine in this review.

**Location:** `ctl/crates/flowd/src/docker_api/server.rs:221`, `:245`, `:255`, `:903`.

The accept loop detaches every request handler. `teardown()` sets the stop flag and joins only the accept thread, then lists/removes run objects and returns. The request handler neither checks the stop flag nor registers in-flight work. An accepted request can still be reading its body, or performing its Engine create request, when teardown completes its final object scan. A delayed handler subsequently creates an object stamped with a run that has already been cleaned up. The returned cleanup report cannot describe objects created after it was assembled.

This crosses the stated lifecycle boundary: teardown promises to remove everything created by the run. The triggering interleaving is (1) accept a valid create connection, (2) delay body completion, (3) teardown scans and returns, (4) complete the request. Even killing the job does not synchronize an Engine request already submitted by its detached handler. Startup orphan reconciliation is eventual recovery, not a clean end to a run; persistent volumes or running children can remain in the meantime.

**Recommendation:** Close admission, cancel or close accepted connections, drain tracked mutation handlers, and only then perform final cleanup. Add a deterministic fake-Engine barrier test that pauses create until cleanup begins, then asserts no resources exist when teardown returns. Bound draining so an unfinished body cannot hang cleanup.

## CTL-02 — P2: Concurrent creates bypass every object quota

**Status:** Confirmed control-flow defect; high confidence. No live concurrent-create reproduction run.

**Location:** `ctl/crates/flowd/src/docker_api/server.rs:856`, `:860`, `:903`, `:919`; same pattern at `:938` and `:967`.

Container creation reads the count under the mutex, releases it, checks the old value, performs the Engine request, then increments the count under a new lock. Volume and network creation use the same sequence. With a cap of one, two accepted handlers can both read zero and both successfully create distinct objects. With many connections, the quota can be exceeded by the entire in-flight batch. The serial test `quotas_hold_and_peaks_are_recorded` (`server_tests.rs:317`) does not exercise this interleaving.

Object quotas are explicitly per-run, but enforced as observations rather than reservations. Children run through the host Docker engine; exceeding the configured object count adds host-side disk, network, and process pressure. Individual child CPU/memory limits do not enforce an aggregate object-count limit.

**Recommendation:** Reserve a slot while holding the lock before releasing it for Engine I/O; include pending reservations in admission and release them on every error. Test concurrent container, network, and volume creates against a fake Engine that holds both requests at a barrier; exactly one may be forwarded with cap one.

## CTL-03 — P1: Proxy request parsing permits unbounded daemon allocation

**Status:** Reproduced locally using the production parser source; high confidence. Host OOM intentionally not attempted.

**Location:** `ctl/crates/flowd/src/docker_api/http.rs:75`, `:77`, `:82`; additional unbounded line reads at `:122`, `:127`, `:137`. Connection fan-out: `server.rs:221`.

`MAX_HEAD` is checked only after `read_line` returns. A valid job peer can stream a line without a newline: the parser continues allocating a `String` above the advertised 16 KiB cap, indefinitely while bytes arrive. Chunk-size and chunk-terminator line reads are also unbounded. Each connection creates another host thread, and these sockets have no parser deadline or admission cap. The client must have access to its run's proxy; this is sufficient for an untrusted CI job to place allocations in flowd's process rather than its own confined process.

**Executed probe:** Copied the unchanged parser portion of `http.rs` into `$HOME/tmp/monorepo-review-ctl/http_probe.rs`, compiled with `rustc --test`, and exercised it over `UnixStream::pair`. After writing 64 KiB without a newline the parser did not reject or return within 100 ms. Adding one newline caused its 16 KiB refusal immediately. One test ran and passed, proving the cap is delayed until the full oversized line is buffered. The probe is outside the repository; it is not permanent regression coverage.

**Recommendation:** Limit reads before allocation (including chunk metadata), reject once the remaining byte budget is exhausted, use deadlines and bounded connection concurrency, and close outstanding connections during teardown. Add oversized unterminated-head/chunk tests and slow-client tests.

## CI and product coherence assessment

The package selector walks reverse normal/dev/build dependencies plus explicitly declared build and Bun edges, and obtains the selector and profile document list from trunk. Its fallback selects all packages for unplaced files and CI/workspace changes. The exercised selftests passed: `bash tests/ci-select-selftest.sh`, `bash ci/skips-selftest.sh` (24 declared runtime skips), and `bash ci/not-run-in-ci-selftest.sh` (212 declared tests excluded from the lane). These counts describe inventory validation, not execution of those skipped tests. The selector script printed successful scenario/control checks; shell scripts do not emit libtest counts.

Coverage remains qualified: `list_ci_packages` is an explicit allowlist; the gate itself states older Forge crates and other UI crates are outside the ordinary `ci` lane. Checks-only and checks-if-empty reports can stand in for zero test executions. The skip ledgers make omissions visible, but a green lane does not prove all runtime/security boundaries ran. Protected-install, host-grant, and namespace evidence requires its owning environment. This is a known architectural evidence gap in the canonical strategy and ledgers, rather than newly discovered evidence that those implementations fail.

The current planner command was `forgectl show --ready`: it reported zero ready entries and 982 total features, 981 archived. That is not proof the product vision is complete and does not establish that these newly identified races have planned remedies. No plan mutation, issue creation, or defect fixing was performed. Root strategy's planner-only operating decision takes precedence over older ctl flow instructions. Reviewed manifests identify ctl crates as MIT/Apache dual licensed, consistent with the product split; no comprehensive dependency-license audit was executed.

## Planner persistence and dependency follow-up

Also traced `ctl/crates/core/src/plan/{mod.rs,lock.rs,yaml.rs,git.rs,schema.rs}` and `dag.rs`. Save holds an advisory per-store lock across projection, sidecar merge and commit, rather than while a long-running command holds the database. Per-entity baseline checks refuse contested edits; publication hashes staged projection bytes, and reference publication uses a compare-and-swap. Schema dispatch reads newer entities while poisoning writes that could discard unknown fields. The code explicitly distinguishes kernel process-exit lock release, sidecar-only writes, and partial per-entity refusal. DAG checks use visited sets; feature dependencies on missing records do not count as closed. Group and barrier edges have separate cycle checks. These paths have substantial race-focused tests under `plan/tests/`, including process and archive races; those Rust suites were read selectively and were not executed here. No additional actionable planner defect was established by this follow-up. Manual writers, unsupported lock filesystems, power-loss durability of directory publication, and all selection/ranking combinations remain unverified.

## Coverage and limits

Read root strategy, ctl instructions, CI configuration and package selector, test gate/report/skip integration, and Docker proxy create policy, bind custody, HTTP client/parser, ownership/lifecycle handling and relevant tests. Examined namespace/privilege and allowlist checks; no additional actionable bypass established. This is a focused deep pass on a privileged integration boundary, not an exhaustive audit of ctl's planner, context engine, authority protocol, workctl loop, or all approximately 26 packages. No full workspace build, CI-image run, live Docker suite, adversarial TLS session, or protected deployment run was performed. No implementation files were changed.

The highest priority is to bound and synchronize the proxy's handling of untrusted requests before treating its cleanup and resource controls as a reliable security boundary.

## Independent verification pass

Rechecked against unchanged baseline `e9ff94649812c1006965bc31faf8910bc24915da` on 2 November 2026. **CTL-01, CTL-02 and CTL-03 are retained**, with the following delivery qualification:

- CTL-01: teardown holds `inner` during its scan, but this does not refute the finding: an already accepted handler can wait for that lock, acquire it after teardown returns, and create. Alternatively its Engine call is outside the lock. Detached workers own the shared state independently. The stop flag is confined to admission, not checked in `serve` or creates.
- CTL-02: reread all three create paths. None reserves its count before Engine I/O; the binder lock in container creation does not cover quota check through increment. The cap-one/two-creators interleaving remains valid. No live Engine race was executed.
- CTL-03: rebuilt and reran the retained unchanged-parser probe with `rustc --test "$HOME/tmp/monorepo-review-ctl/http_probe.rs" -o "$HOME/tmp/monorepo-review-ctl/http_probe_verify"` and ran that binary: **1 passed, 0 failed**. Source comparison reconfirmed unbounded `read_line` before checking `MAX_HEAD`, including chunk metadata. This demonstrates late enforcement; it does not measure host OOM.

Actual exposure is a **granted Docker API CI step**, not every Platform task. `ctl/crates/flowd/src/server.rs:1259` starts `DockerApiRun` only when `granted.docker_api()`; `docker_api/wiring.rs:269` starts this proxy. Melt's Docker conformance lane documents this transport, but ordinary Platform FastEnv tasks are a separate path. Correct these before offering that CI capability to untrusted tenants; they need not block a deployment that excludes it. Keep lifecycle synchronization and atomic quota admission as separate acceptance criteria even if implemented in one feature. No further ctl defect is asserted by this verification.
