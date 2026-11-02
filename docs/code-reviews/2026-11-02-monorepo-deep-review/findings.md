# Findings

Revision: `e9ff94649812c1006965bc31faf8910bc24915da`. Every finding was confirmed in the code by the verification pass. P1 means a guarantee is broken on a path that is live today or is the next delivery step. P2 means the defect is narrower, or sits behind a capability that is not yet turned on. The [README](README.md) gives the remediation order. Every fixable finding is filed in the forgectl plan on 2 November 2026, in the Plan feature column. The area reports keep their first-pass headings, so a link below may land on a heading that still says P1 for a finding this index rates P2. The index is the verdict.

Dispositions:

- **Fix:** schedule it in pick order.
- **Gate:** fix it before the named capability is turned on.
- **Not fixed:** a deprecated crate; removal resolves it.

| ID      | Priority | Disposition                                      | Finding                                                                                                             | First pass | Detail                                                                                                                   | Plan feature                                    |
| ------- | -------- | ------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------- | ---------- | ------------------------------------------------------------------------------------------------------------------------ | ----------------------------------------------- |
| RES-01  | P1       | Fix (loop)                                       | The shared compile store is idle for hand-run gates and host builds. Only the paused `forgectl run-ci` mounts it.   | new        | Below                                                                                                                    | `loop-shared-compile-store-for-hand-runs`       |
| PLAT-02 | P1       | Fix                                              | Snapshot admission buffers the whole expanded Git tree before its size check, and keeps three copies of each file   | P1         | [Platform](platform-review.md#plat-02--p1-snapshot-admission-buffers-the-expanded-git-tree-before-checking-its-limit)    | `platform-single-copy-bounded-source-admission` |
| PLAT-05 | P1       | Fix                                              | FastEnv frees capacity before cleanup proves the old processes are gone, at four call sites                         | P1         | [Platform](platform-review.md#plat-05--p1-restart-can-free-fastenv-capacity-before-the-old-processes-are-confirmed-dead) | `fastenv-confirm-cleanup-before-release`        |
| PROD-01 | P2       | Fix                                              | melt-ui accepts an ungranted named action that shares a granted action's capability. Platform guards it.            | P1 → P2    | [Products](products-review.md#prod-01--p2-melt-ui-accepts-ungranted-actions-sharing-a-capability)                        | `melt-ui-named-action-authorization`            |
| PLAT-06 | P2       | Fix                                              | A global span key lets one tenant suppress another tenant's span on a shared host                                   | P2         | [Platform](platform-review.md#plat-06--p2-span-deduplication-allows-one-tenant-to-suppress-another-tenants-span)         | `anomaly-tenant-safe-scrubbed-telemetry`        |
| PLAT-07 | P2       | Fix                                              | Log severity text skips PII scrubbing                                                                               | P2         | [Platform](platform-review.md#plat-07--p2-the-log-scrubber-omits-caller-controlled-severity-text)                        | `anomaly-tenant-safe-scrubbed-telemetry`        |
| PLAT-04 | P2       | Fix, with PLAT-02                                | Snapshots lose executable bits and turn symlinks into files. The fix keeps the executable bit and refuses symlinks. | P2         | [Platform](platform-review.md#plat-04--p2-accepted-snapshots-discard-executable-and-symlink-semantics)                   | `platform-single-copy-bounded-source-admission` |
| PLAT-01 | P2       | Gate: CCSD proxy activation                      | The CCSD proxy sends injected credentials as plaintext to HTTPS endpoints on ports other than 443                   | P1 → P2    | [Platform](platform-review.md#plat-01--p1-ccsd-sends-credentials-without-tls-to-https-destinations-on-non-443-ports)     | `ccsd-proxy-https-by-scheme-and-framing`        |
| PLAT-03 | P2       | Gate: CCSD proxy activation                      | The CCSD proxy treats one socket read as a whole HTTP request                                                       | P2         | [Platform](platform-review.md#plat-03--p2-proxy-treats-one-socket-read-as-a-complete-http-request)                       | `ccsd-proxy-https-by-scheme-and-framing`        |
| CTL-03  | P2       | Gate: `docker_api` lane                          | The Docker API proxy buffers an unterminated request line without bound                                             | P1 → P2    | [ctl](ctl-review.md#ctl-03--p1-proxy-request-parsing-permits-unbounded-daemon-allocation)                                | `ctl-docker-api-bounded-requests`               |
| CTL-01  | P2       | Gate: `docker_api` lane                          | A detached handler can create an object after teardown's final scan                                                 | P1 → P2    | [ctl](ctl-review.md#ctl-01--p1-accepted-proxy-requests-can-create-resources-after-teardown)                              | `ctl-docker-api-admission-and-teardown`         |
| CTL-02  | P2       | Gate: `docker_api` lane                          | Concurrent creates exceed the per-run object quotas                                                                 | P2         | [ctl](ctl-review.md#ctl-02--p2-concurrent-creates-bypass-every-object-quota)                                             | `ctl-docker-api-admission-and-teardown`         |
| CTL-04  | P2       | Gate: `docker_api` lane                          | A chunk size added without `checked_add` (`docker_api/http.rs:127`) panics the handler thread                       | new        | Below                                                                                                                    | `ctl-docker-api-bounded-requests`               |
| PROD-02 | P2       | Gate: a remote approved upstream                 | Blueprint follows upstream redirects past the disclosure allowlist                                                  | P1 → P2    | [Products](products-review.md#prod-02--p1-blueprint-redirects-bypass-the-rule-disclosure-allowlist)                      | `blueprint-engine-refuses-upstream-redirects`   |
| PROD-04 | P2       | Gate: collaborative Chord                        | A rejoining connection keeps its old session subscription, in both the Rust and the TypeScript servers              | P2         | [Products](products-review.md#prod-04--p2-chord-rejoin-retains-the-former-session-subscription)                          | `chord-single-session-membership`               |
| PROD-03 | P2       | Resolved by removal (sf-remove-appliance-crates) | The appliance serves knowledge pages without auth on all interfaces                                                 | P1 → P2    | [Products](products-review.md#prod-03--p1-forge-exposes-localhost-only-knowledge-pages-on-all-interfaces)                | none: removed by `sf-remove-appliance-crates`   |
| PROD-06 | P2       | Resolved by removal (sf-remove-appliance-crates) | Viewer and Auditor sessions can create issues                                                                       | P1 → P2    | [Products](products-review.md#prod-06--p1-read-only-forge-roles-can-reach-issue-creation)                                | none: removed by `sf-remove-appliance-crates`   |
| PROD-07 | P2       | Resolved by removal (sf-remove-appliance-crates) | `POST /studio/docs` has no write-role guard (`crates/sf-serve/src/routes/ingest.rs:432`)                            | new        | Below                                                                                                                    | none: removed by `sf-remove-appliance-crates`   |
| PROD-05 | P2       | Resolved by removal (sf-remove-appliance-crates) | Appliance handlers discard the workspace transaction, then query an unscoped pool                                   | P1 → P2    | [Products](products-review.md#prod-05--p1-appliance-request-handlers-discard-workspace-transactions-before-querying)     | none: removed by `sf-remove-appliance-crates`   |

## Findings added by the verification pass

### RES-01 — P1: the shared compile store is idle

`forge-rustc-cache` is installed at `~/.local/bin`, and `ctl/docs/technical/rustc-cache.md` makes it "one compile store for every host build". Only `forgectl run-ci` mounts it (`.forgectl.yaml:83`). Under the planner-only loop that command is paused. The hand-run CI-image command in the root `AGENTS.md` sets a private `CARGO_TARGET_DIR` and no wrapper. `~/tmp/superfield-worktrees/monorepo/.cargo/config.toml`, which `forgectl cache enable` writes, does not exist.

On 2 November 2026 the host store held 1.3 MB. The CI user's `target/` held 36 GB. Each worktree held its own `target/`, from 0.8 to 6.7 GB. The store was built for exactly this case: 432 GB of per-worktree cargo output on 14 October 2026.

Remedy: run `forgectl cache enable` for the worktree folder. Pass the wrapper and the store into the hand-run CI-image command. Proof: a second build of an unchanged tree in another worktree reports cache hits and no compiles. Defeat run: unset the wrapper and show the compiles return.

### CTL-04 — P2: unchecked chunk-size addition

`ctl/crates/flowd/src/docker_api/http.rs:127` checks `body.len() + size > MAX_BODY` with plain addition. In a release build a huge chunk size wraps. The following `vec!` then panics with "capacity overflow" and kills the handler thread. Use `checked_add`, and fix it with CTL-03.

### PROD-07 — P2: document upload has no write guard

`POST /studio/docs` (`crates/sf-serve/src/routes/ingest.rs:432`) runs `ingest_document` with no role check, like PROD-06. Resolved by removal: `sf-serve` was deleted in `sf-remove-appliance-crates`. PROD-03, PROD-05 and PROD-06 are resolved the same way.

### Widened first-pass findings

- PLAT-05 also covers `wire_server.rs:2056` (`abandon_prepared`) and `watchdog.rs:924`. The recovery path's kill error already propagates. The gap there is a kill that succeeds while members survive.
- PROD-04 also covers `studio/server/hub.ts:132-167`.
- PLAT-02 also covers the three copies: memory, the staging directory, and `fs::copy` into the source volume (`platform/src/task_executor.rs:550`).

## Other issues the reports raise

These are not numbered findings. Each is filed so that nothing the reports flag is left only in prose.

| Issue                                                                                                                                         | Where raised                                     | Plan feature                                              |
| --------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------ | --------------------------------------------------------- |
| nexum runtime-signal graph insert reads before it inserts, with no uniqueness guard found. Unconfirmed.                                       | products-review.md, Additional traced coverage   | `nexum-runtime-signal-concurrent-insert-scout`            |
| Strategy status rows (ccsd, Blueprint) and architecture storage wording are stale against the code                                            | products-review.md, Leanness; verification pass  | `docs-reconcile-status-tables-and-architecture-summaries` |
| Platform calls melt-ui a pinned library                                                                                                       | verification pass                                | removed by `melt-ui-named-action-authorization`           |
| Rust target directories under `~/tmp` reached nearly 800 GB of duplicate compiles. A first glob measurement found 264 directories and 240 GB. | owner report, 2 November 2026; related to RES-01 | `scout-why-rust-target-dirs-reached-800gb`                |

Verification gaps the reports list (live database journeys, protected host proof, browser and accessibility, restore, vulnerability scan) are limits of this review, not defects. Where a feature turns a capability on, its acceptance criteria carry the proof. They are not filed as separate work.

## Dependency edges

- `melt-browser-client-telemetry` depends on `anomaly-tenant-safe-scrubbed-telemetry`.
- `melt-web-reference-app` depends on `melt-ui-named-action-authorization`, `melt-browser-client-telemetry` and `blueprint-web-rules`.
- `ctl-docker-api-admission-and-teardown` depends on `ctl-docker-api-bounded-requests`.
- `loop-shared-compile-store-for-hand-runs` depends on `scout-why-rust-target-dirs-reached-800gb`, which decides whether it is kept, widened or replaced.
- `nexum-runtime-signal-concurrent-insert-scout` depends on `nexum-off-sf-db`.
- `sf-remove-appliance-crates` depends on `nexum-off-sf-db` and `sf-remove-unused-crates`.

Not wired, by design: `fastenv-confirm-cleanup-before-release` should precede native-execution acceptance in `ctl-agent-sandbox-on-fastenv`, and `ccsd-proxy-https-by-scheme-and-framing` should precede CCSD proxy activation. That feature is claimed by another session, so adding the edge is the owner's call.
