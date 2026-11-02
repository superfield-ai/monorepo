# Alignment with the owner's requirements

Added 2 November 2026, after an adversarial check of this review against the code and against the requirements already recorded in the canonical documents. The owner restated those requirements the same day. None of them is new. This file supersedes the review's severities, remedies and remediation order wherever they conflict. The findings themselves stand. All sixteen were confirmed in the code.

## The requirements this review answers to

1. **Code-aware, resource-minimal SDLC.** [docs/technical/code-aware-sdlc.md](../../technical/code-aware-sdlc.md). Jobs are scoped by the code graph. A check runs once per input fingerprint. Trees, build outputs, images and volumes are copy-on-write. No loop step exists without an effect. It cites the earlier source of each requirement. "Lead with code-aware branching", engineering strategy section 4, points to it.
2. **Instant-on, instant-off production.** Melt services are fastenv containers that start on demand and stop when idle (same specification, section 4).
3. **The `sf-*` appliance crates are deprecated.** They take no features. Their defects are recorded and not fixed. They are removed by the `sf-deprecation` plan group (engineering strategy section 3, "The `sf-*` appliance crates are deprecated", which makes explicit the section 2 rule to read them as patterns only).
4. **Demos run on plain HTML with Alpine.js.** Chord and Vamp are shown through `studio/chord-client-js` in a Melt reference app on the carbonext-web framework. Wham stays research. Plan group `web-reference`.
5. **Planner only.** workctl and flowd are paused (engineering strategy section 4, 30 October 2026).
6. **Buy versus build.** An inert, mature import beats a hand-written copy (engineering strategy section 3).

## Revised severity

The review gave nine P1 and seven P2. After the reachability check it is four P1 and twelve P2.

| Finding                                                      | Was | Now           | Reason                                                                                                                           |
| ------------------------------------------------------------ | --- | ------------- | -------------------------------------------------------------------------------------------------------------------------------- |
| PLAT-02 snapshot buffers the whole tree                      | P1  | P1            | Live on every submitted request. Any user can make a tenant by a first claim.                                                    |
| PLAT-05 FastEnv frees capacity before cleanup                | P1  | P1            | Scale-to-zero (requirement 2) releases and reclaims capacity all the time. Truthful release is its core.                         |
| PROD-06 read-only roles create issues                        | P1  | P1, not fixed | Deprecated appliance (requirement 3)                                                                                             |
| PROD-03 knowledge pages without auth                         | P1  | P1, not fixed | Deprecated appliance                                                                                                             |
| CTL-01 creates after teardown                                | P1  | P2            | The step has exited before teardown. Only an in-flight Engine call or a handler waiting on the lock remains. The lane is paused. |
| CTL-03 unbounded request line                                | P1  | P2            | Reached only by the owner's own CI job, behind an `SO_PEERCRED` check. The lane is paused.                                       |
| PLAT-01 plaintext credentials on non-443 ports               | P1  | P2            | The CCSD proxy is a non-deployable prototype (`ccsd/docs/plan.md:9`). It blocks activation.                                      |
| PROD-02 Blueprint redirects                                  | P1  | P2            | `approved_upstreams` ships empty. It becomes P1 when a remote upstream is approved.                                              |
| PROD-05 lost workspace transactions                          | P1  | P2, not fixed | Leaks between apps of one company, not between customers. Deprecated appliance.                                                  |
| CTL-02, PLAT-03, PLAT-04, PLAT-06, PLAT-07, PROD-01, PROD-04 | P2  | P2            | Unchanged                                                                                                                        |

## Revised remediation order

Each item is one feature unless noted. None adds a loop step that the specification's CA-6 would remove. A regression test lives in the package the fix touches, so the code-aware selection runs it.

1. **Snapshot admission as one bounded, single-copy pass** (PLAT-02 and PLAT-04 together). Sum the `ls-tree -l` sizes and refuse early. Stream objects with `git cat-file --batch`. Keep the executable bit in `SnapshotFile`. Refuse symlinks at admission, because every snapshot reader requires regular files (`platform/src/blueprint.rs:819`). Today a blob is held in memory, written to a staging directory, then copied with `fs::copy` into the source volume (`platform/src/task_executor.rs:550`). That is three copies. Under RM-1 it should be one content-addressed tree, shared copy-on-write by every task that uses it.
2. **One FastEnv cleanup helper** (PLAT-05). Every `kill_and_remove` caller ignores its result: `recovery.rs:261`, `wire_server.rs:2056`, `wire_server.rs:3568` and `watchdog.rs:924`. One helper keeps the charge unless cleanup returns `Ok(true)`. This is a precondition of scale-to-zero.
3. **Tenant-safe telemetry** (PLAT-06, PLAT-07). Put the tenant in the span key and conflict target now. One Platform host serves many tenants from one Postgres (`platform/docs/architecture.md:53`, `:472`). The review was wrong that the topology lowers exposure. Scrub `severity_text`, which is one line. Do this before `melt-browser-client-telemetry`, which feeds browser spans into the same store.
4. **Named-action authorization in melt-ui** (PROD-01). Make `execute_action` require `is_action_granted`. Then delete Platform's wrapper (`platform/src/surfaces.rs:640`). Keep its regression at `:2821` as the cross-check.
5. **Delivery acceptance on the reference web app.** The review's `melt-platform-delivery-acceptance` becomes `platform-demo-on-web-reference` plus `melt-web-reference-app`. They run on plain HTML with Alpine, not Wham. They also record disk and cold-start numbers (specification RM-6 and IO-2).
6. **One bounded HTTP request reader** (PLAT-01, PLAT-03, CTL-03). Copy the bounded, deadline-limited `httparse` loop in `crates/fastenv/src/relay.rs:1160-1210`. Do not keep three hand-written readers. CCSD keeps its strict parser for what comes after the head. Pick TLS by scheme, not by port. Only tests may point at a plaintext upstream. Do this before CCSD proxy activation.
7. **Blueprint redirects** (PROD-02). Use `redirect: "error"`, as Platform's own clients already refuse redirects (`.redirects(0)` in `platform/src/dave.rs:396`).
8. **Chord rejoin** (PROD-04). Fix `studio/chord-server-rs` and `studio/server/hub.ts`, which has the same bug, against one shared adversarial vector.
9. **ctl Docker API proxy** (CTL-01, CTL-02, CTL-03). Make only the small fixes, and only if the `docker_api` lane resumes: reserve the quota slot under the existing lock, with about five lines and a rollback; then the bounded reader of item 6. The specification moves CI onto fastenv (`ctl-ci-fastenv-backend`). Per-run Docker objects are the duplication RM-3 removes. Hardening the proxy further is effort against the direction.
10. **Appliance** (PROD-03, PROD-05, PROD-06). Not fixed. Removed by `sf-remove-appliance-crates`.

## Recommendations withdrawn

- **"No dependency or implementation was demonstrated safely removable."** Wrong. `sf-eval`, `sf-connector` and `sf-notify` have no dependents. Three hand-written HTTP request readers can become one `httparse` loop, which is already in `Cargo.lock`. Platform's action-authorization wrapper goes once melt-ui checks the named grant.
- **PROD-05's constrained database roles and transaction threading through every data API.** This would be a rewrite of a deprecated product.
- **PROD-03's "enforce loopback."** An appliance with a web console must listen on the network. The appliance is deprecated anyway.
- **PLAT-04's "restore symlinks."** This would break task, deploy and Blueprint, which read regular files only.
- **PLAT-06's "single-organization topology lowers exposure."** One host serves many tenants.
- **The broad delivery-acceptance feature.** It is replaced by item 5.

## Defects the review missed

- `POST /studio/docs` has no write-role guard (`crates/sf-serve/src/routes/ingest.rs:432`). Deprecated appliance, not fixed.
- The TypeScript Chord hub has the same rejoin bug (`studio/server/hub.ts:132-167`). Fixed with item 8.
- Two more FastEnv sites release before cleanup is confirmed (`wire_server.rs:2056`, `watchdog.rs:924`). Fixed with item 2.
- `ctl/crates/flowd/src/docker_api/http.rs:127` adds a chunk size without `checked_add`. A huge size panics the handler thread with "capacity overflow". Fixed with item 9.

## What the review overlooked about resource use

The review graded security and correctness. It did not grade resource use, which is now a product requirement.

- The snapshot path keeps three copies of every file (item 1).
- The Docker API proxy creates per-run objects that a sweep must later find (item 9). RM-5 replaces sweeps with reference counts.
- The review's own workers each built into a private `CARGO_TARGET_DIR`: `platform-review-evidence/target`, `products-review-target` and `platform-review-reverify-target`. Each is a full build output. Later reviews should use the shared compiler cache (RM-2) and measure their disk (RM-6).
