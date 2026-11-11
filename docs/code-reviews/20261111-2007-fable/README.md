# Adversarial code review, 11 November 2026

Status: first pass complete, 11 November 2026. Reviewer: Claude Fable.

Reviewed revision: `d7a479d2b22958f9009ef2e094ef3ffa1bc565bb` (main, 11 November 2026).

The owner asked three questions. Does the code achieve the strategic product goals? Is the protocol as simple as it could be? Is the code as secure as it could be? The owner also asked for a review of the open GitHub issues.

## The three answers

**Goals: no, not yet.** The identity core, the Git forge and the ledger are proven by tests that run the real binary. Every milestone that executes customer work is proven on fixtures only. Payment is a mock. Nothing is deployed. The plan shows zero open features while the strategy still names unbuilt customer-path work. [Chapter 1](01-strategic-goals.md) has the grading.

**Protocol: the cores are small, the surfaces around them are not.** The repository holds eleven wire protocols. The claim handshake, the QUIC frames, the Chord frames and the CCSD frames are each near minimal. The cost sits in duplicate mechanisms and dead verbs. Four of the nine P1 findings come from two code paths that read one message in two ways. [Chapter 2](02-protocols.md) lists what can be deleted.

**Security: no.** Tenant isolation held on every Platform route that was traced. Token verification, SQL binding, OCI unpacking and peer credentials held under attack. Nine P1 findings remain on live or next-step paths. Every one sits where two layers hand off. [The finding index](#finding-index) lists them.

## Read this first

One finding needs action before any other work. Any valid agent token can mint a new token for any subject with all four scopes. The request is `POST /v1/tokens/` with a trailing slash. The auth layer compares the raw path (`platform/src/edge.rs:147`). The router trims slashes before it matches (`melt/crates/melt-http/src/router.rs:63-68`). The detail is in the Melt chapter, under the token mint finding (MELT-N-1).

## Chapters

| Chapter                                           | Covers                                                            |
| ------------------------------------------------- | ----------------------------------------------------------------- |
| [1. Strategic goals](01-strategic-goals.md)       | Each milestone graded against the code, across all products       |
| [2. Protocols](02-protocols.md)                   | Every wire protocol counted, with a deletion list                 |
| [3. Platform](03-platform.md)                     | `platform/`                                                       |
| [4. Melt, flow and anomaly](04-melt.md)           | `melt/`, `crates/flow`, `crates/flow-model`, `anomaly/`           |
| [5. ctl, CI gates and the loop](05-ctl.md)        | `ctl/`, `ci/`, `scripts/ci-gates.sh`                              |
| [6. FastEnv and CCSD](06-fastenv-ccsd.md)         | `crates/fastenv`, `ccsd/`                                         |
| [7. Product suite](07-product-suite.md)           | Chord, Studio, Blueprint, Wham, Sharp, Nexum, `evals/`            |
| [8. Open GitHub issues](08-open-github-issues.md) | All 24 open issues, the plan, the 2 November remediation features |

## Finding index

P1 means a guarantee is broken on a path that is live today or is the next delivery step. P2 means the defect is narrower, or sits behind a capability that is not yet on. P3 findings are in the chapters only.

"Reread" means the lead reviewer read the cited lines again after the area reviewer reported. It does not mean the defect was executed. Nothing in this review was built or run.

### P1

| Finding                                   | ID       | What breaks                                                                                                          | Evidence                                                                                 | Reread |
| ----------------------------------------- | -------- | -------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------- | ------ |
| Token mint through a trailing slash       | MELT-N-1 | Any valid agent token mints a 24-hour token for any subject with all four scopes                                     | `melt/crates/melt-http/src/router.rs:63-68`; `platform/src/edge.rs:147`, `:355`, `:1590` | Yes    |
| Caller publishes its own task result      | PLAT-N-1 | A customer ends its own running task or deployment. The executor keeps running. No usage is billed.                  | `platform/src/requests.rs:783-802`; `platform/src/dispatch.rs:409-424`, `:773-776`       | Yes    |
| FastEnv verb read from two keys           | FENV-N-1 | A token that grants one read verb runs the attest and agent volume queries                                           | `crates/fastenv/src/socket_grant.rs:1286-1291`; `crates/fastenv/src/wire_server.rs:1340` | Yes    |
| FastEnv release without confirmed cleanup | FENV-N-2 | `stop`, natural exit and `remove` free capacity and detach volumes on an unchecked kill                              | `crates/fastenv/src/wire_server.rs:3080-3084`, `:3140-3149`, `:3414-3418`                | Yes    |
| FastEnv egress dies after 30 seconds      | FENV-N-3 | A job that opens its first outbound connection later than 30 seconds after `prepare` has no egress. It fails closed. | `crates/fastenv/src/relay.rs:118`, `:2170-2178`, `:2448-2462`                            | No     |
| Compile store writable by branch code     | CTL-N-1  | A hand-run gate can plant a compiled artifact that every other worktree and host build reuses                        | `AGENTS.md:36-40`; `ctl/docs/technical/rustc-cache.md:102-103`                           | Yes    |
| Gate passes with zero tests before commit | CTL-N-3  | The selector diffs commits only. A gate run on uncommitted work selects nothing and prints OK.                       | `ci/select-packages.sh:138`; `scripts/ci-gates.sh:671-672`                               | Yes    |
| Caller picks the gate authority           | CTL-N-5  | `FLOWD_SOCKET`, `XDG_CONFIG_HOME` or `HOME` point forgectl at a daemon the caller runs                               | `ctl/crates/core/src/config.rs:218`, `:1082-1085`; `ctl/src/cmd/feature.rs:207-232`      | No     |
| Plan shows zero open work                 | PLAN-1   | 1206 features archived, none open, while sixteen strategy items have no feature. See chapter 8.                      | `forgectl show --ready`; `docs/engineering-strategy.md:696-726`                          | Yes    |

### P2

| Finding                                         | ID       | Chapter | Note                                                                                         |
| ----------------------------------------------- | -------- | ------- | -------------------------------------------------------------------------------------------- |
| Bearer middleware skips revocation              | MELT-N-2 | 4       | Platform's edge uses it                                                                      |
| OTLP receiver reads the body before the token   | MELT-N-3 | 4       | Four stalled uploads stop ingestion                                                          |
| QUIC accept awaits each handshake inline        | MELT-N-4 | 4       | One stalled handshake blocks new connections                                                 |
| QUIC buffers 16 MiB before authorization        | MELT-N-5 | 4       |                                                                                              |
| Queue tables have no tenant column              | MELT-N-6 | 4       | Plausible, no two-tenant deployment found                                                    |
| Recovery-key rotation is not one transaction    | PLAT-N-2 | 3       | A fault strands the tenant with no recovery key                                              |
| Empty price catalog fails open                  | PLAT-N-3 | 3       | Service requests run unbilled                                                                |
| Canceled requests keep snapshots forever        | PLAT-N-4 | 3       | Unbilled disk fill                                                                           |
| Admission has no reservation                    | PLAT-N-5 | 3       | Parallel Dave replies all pass on one cent                                                   |
| Open onboarding routes have no rate limit       | PLAT-N-6 | 3       | Rows are never purged                                                                        |
| Anti-Sybil signals are forgeable                | PLAT-N-7 | 3       | Plausible                                                                                    |
| Store entry writes outside `target/`            | CTL-N-2  | 5       | An absolute output name deletes that file                                                    |
| Run-time file readers escape selection          | CTL-N-4  | 5       |                                                                                              |
| `adopt-merged` starts flowd                     | CTL-N-6  | 5       | Contradicts planner only                                                                     |
| The v2 gate audits as uid 0                     | CTL-N-7  | 5       | Blocks Stage 4                                                                               |
| The v2 gate ignores the replay flag             | CTL-N-8  | 5       | Plausible                                                                                    |
| `build-output release` deletes any ledger path  | CTL-N-9  | 5       |                                                                                              |
| Relay pump spins on a reset                     | FENV-N-4 | 6       | Plausible                                                                                    |
| Relay revoke skips a slot mid-connect           | FENV-N-5 | 6       |                                                                                              |
| Agent volume check-then-open race               | FENV-N-6 | 6       | Plausible                                                                                    |
| Disk limit counts a failed walk as zero         | FENV-N-7 | 6       |                                                                                              |
| CCSD key store has one global cap               | CCSD-N-1 | 6       | Keys are memory-only. A restart destroys them.                                               |
| Leak monitor skips the last 4 KiB of a batch    | CCSD-N-2 | 6       |                                                                                              |
| Proxy leaks authorization slots                 | CCSD-N-3 | 6       |                                                                                              |
| Proxy has no connect timeout                    | CCSD-N-4 | 6       | Plausible                                                                                    |
| Studio token gate accepts a broadcast name      | SUITE-1  | 7       | The area reviewer rated it P1. Lowered here: the TypeScript Studio is off the customer path. |
| Publish overwrites the authority baseline       | SUITE-2  | 7       | Lowered from P1 for the same reason                                                          |
| No WebSocket Origin check                       | SUITE-3  | 7       |                                                                                              |
| web-reference trusts the browser's role         | SUITE-4  | 7       | This one is on the demo path                                                                 |
| Rust Vamp gate does not validate the schema     | SUITE-5  | 7       |                                                                                              |
| No frame size limit in Chord servers            | SUITE-6  | 7       |                                                                                              |
| Blueprint returns rule text to the caller       | SUITE-7  | 7       | Lowered from P1: no real upstream is approved. Fix before one is.                            |
| Blueprint engine starts with zero rules         | SUITE-8  | 7       | The old fail-open loader in a smaller form                                                   |
| Sharp land gate reads policy from the candidate | SUITE-9  | 7       |                                                                                              |
| Sharp merge runs build scripts                  | SUITE-10 | 7       |                                                                                              |
| Nexum search has no workspace filter            | SUITE-11 | 7       | No caller exists                                                                             |

## The pattern

The 2 November review found guarantees lost at handoffs. All twenty of its remediation features merged. The same pattern is still the main defect class, in new places.

- **One message, two readers.** The auth layer and the router read a path differently (MELT-N-1). The grant gate and the wire server read a verb from different keys (FENV-N-1). The v2 gate rebuilds a v1 request and drops the session (CTL-N-7).
- **A fix applied at the cited lines only.** The cleanup fix reached the four sites the last review named. It did not reach `stop`, natural exit and `remove` (FENV-N-2). The compile store fix mounted the store read-write (CTL-N-1).
- **A second writer for one state.** The customer and the dispatcher can both end a request (PLAT-N-1).
- **A check that passes on nothing.** The gate passes with no tests selected (CTL-N-3). The price gate passes with no price loaded (PLAT-N-3). The Blueprint engine starts with no rules (SUITE-8).

## What to do, in order

1. Fix the token mint finding (MELT-N-1). Normalize the path once, in the router, before any middleware reads it. Add the trailing-slash case to `platform/tests/auth.rs`.
2. Delete the seven caller-as-executor routes in Platform. This removes the result finding (PLAT-N-1) with no new code.
3. Make FastEnv's gate and server share one function that names the verb (FENV-N-1). Route every release through `confirm_cleanup` (FENV-N-2).
4. Mount the compile store read-only in the hand-run recipe in `AGENTS.md`, as the ctl doc requires (CTL-N-1). Make the selector include the working tree (CTL-N-3).
5. File the sixteen untracked strategy items as plan features, or strike them from the strategy (PLAN-1). Chapter 8 lists them.
6. Close all 24 GitHub issues. Chapter 8 gives the reason for each.
7. Decide the fate of the orphans: Nexum, most of Sharp, Wham, the TypeScript Studio, `evals/`. Chapter 1 has the line counts.
8. Rewrite or retire `docs/prd.md`. It describes an on-prem appliance whose code was removed on 2 November 2026.

## Plan features

Every remediation is filed in the forgectl plan (11 November 2026), in rank order below. Lower rank runs first. Features are in the group `fable-review-remediation`. The five ctl and CI features are in `consumer-findings`, as the root `AGENTS.md` requires for harness defects. Each carries criteria, a test plan with a defeat run, and a handoff that names files and lines. Three are scouts that end in an owner decision.

| Rank | Plan feature                                               | Findings                                    |
| ---- | ---------------------------------------------------------- | ------------------------------------------- |
| 50   | `melt-http-one-path-normalization`                         | MELT-N-1                                    |
| 60   | `platform-remove-caller-as-executor-routes`                | PLAT-N-1                                    |
| 70   | `plan-refile-untracked-strategy-items`                     | PLAN-1                                      |
| 80   | `loop-compile-store-read-only-for-hand-runs`               | CTL-N-1, CTL-N-2, CTL-N-14                  |
| 85   | `ci-selector-includes-working-tree-and-runtime-readers`    | CTL-N-3, CTL-N-4                            |
| 90   | `forgectl-build-output-release-path-safety`                | CTL-N-9 to CTL-N-13                         |
| 100  | `melt-http-bearer-auth-checks-revocation`                  | MELT-N-2, MELT-N-7                          |
| 110  | `melt-quic-bounded-handshake-and-preauth-buffer`           | MELT-N-4, MELT-N-5                          |
| 150  | `orphan-code-keep-or-delete-decisions`                     | SUITE-11, the orphan list                   |
| 160  | `docs-reconcile-canonical-documents-with-code`             | every stale document line                   |
| 170  | `github-close-stale-issues-and-plan-issue`                 | the 24 open issues                          |
| 190  | `fastenv-one-verb-reader-for-gate-and-server`              | FENV-N-1, FENV-N-8, FENV-N-10               |
| 192  | `fastenv-every-release-confirms-cleanup`                   | FENV-N-2, FENV-N-9                          |
| 194  | `fastenv-egress-slots-survive-and-revoke`                  | FENV-N-3, FENV-N-4, FENV-N-5                |
| 200  | `platform-billing-fails-closed-with-reserved-admission`    | PLAT-N-3, PLAT-N-5                          |
| 205  | `platform-recovery-key-rotation-one-transaction`           | PLAT-N-2, PLAT-N-9                          |
| 210  | `anomaly-receiver-token-before-body`                       | MELT-N-3                                    |
| 215  | `platform-request-storage-released-and-bounded`            | PLAT-N-4, PLAT-N-10, PLAT-N-14              |
| 220  | `platform-onboarding-rate-limit-and-purge`                 | PLAT-N-6, PLAT-N-12                         |
| 225  | `platform-backup-covers-snapshots-and-artifacts`           | PLAT-N-17                                   |
| 230  | `platform-edge-hygiene-and-dead-surface`                   | PLAT-N-8, N-11, N-13, N-15, N-16            |
| 235  | `web-reference-server-bound-chord-role`                    | SUITE-4                                     |
| 240  | `fastenv-volume-open-and-disk-limit-hardening`             | FENV-N-6, FENV-N-7, FENV-N-11               |
| 245  | `ccsd-key-store-quota-delete-and-durability`               | CCSD-N-1                                    |
| 250  | `ccsd-proxy-slot-release-and-timeouts`                     | CCSD-N-3, CCSD-N-4                          |
| 255  | `ccsd-monitor-tail-policy-signature-and-wipes`             | CCSD-N-2, CCSD-N-5 to CCSD-N-8              |
| 300  | `melt-queue-tenant-scope-scout`                            | MELT-N-6                                    |
| 320  | `melt-protocol-dead-surface-removal`                       | MELT-N-9, MELT-N-10, the Melt deletion list |
| 330  | `platform-anti-sybil-signals-scout`                        | PLAT-N-7                                    |
| 400  | `forgectl-gate-authority-not-caller-chosen`                | CTL-N-5, CTL-N-6                            |
| 410  | `flowd-v2-gate-carries-session-and-drops-dead-transports`  | CTL-N-7, CTL-N-8                            |
| 500  | `blueprint-engine-fails-closed-and-bounds-rule-disclosure` | SUITE-7, SUITE-8                            |
| 600  | `chord-rs-schema-gate-frame-limits-and-one-contract`       | SUITE-5, SUITE-6, SUITE-12, SUITE-13        |
| 610  | `studio-token-gate-origin-and-baseline`                    | SUITE-1, SUITE-2, SUITE-3, SUITE-15         |
| 700  | `sharp-land-gate-policy-from-trunk-and-no-build-scripts`   | SUITE-9, SUITE-10                           |

### Dependency edges

Corrected on 11 November 2026 after the owner asked whether the graph was right. The first filing had three edges. It also left every feature in one group with `parallel_safe` false, so the selector could run only one feature at a time.

- `melt-http-bearer-auth-checks-revocation` waits on `melt-http-one-path-normalization`.
- `platform-onboarding-rate-limit-and-purge` waits on `melt-http-one-path-normalization`. A limiter keyed by path needs the one path reader first.
- `platform-edge-hygiene-and-dead-surface` waits on `platform-remove-caller-as-executor-routes`. The route deletion decides which aliases are dead.
- `melt-protocol-dead-surface-removal` waits on `melt-queue-tenant-scope-scout`. The scout decides whether the queue scope fields stay.
- `flowd-v2-gate-carries-session-and-drops-dead-transports` waits on `forgectl-gate-authority-not-caller-chosen`. The owner's gate decision comes first.
- `studio-token-gate-origin-and-baseline`, `sharp-land-gate-policy-from-trunk-and-no-build-scripts`, `chord-rs-schema-gate-frame-limits-and-one-contract` and `github-close-stale-issues-and-plan-issue` wait on `orphan-code-keep-or-delete-decisions`.
- `docs-reconcile-canonical-documents-with-code` waits on `orphan-code-keep-or-delete-decisions` and `plan-refile-untracked-strategy-items`.

The group has six subgroups, one per product area. The selector never runs two features of the primary's subgroup together. 27 features are `parallel_safe`. Eight stay serial because they delete surface or edit many documents. Features that share a file have no edge: the selector's touchpoint check keeps them apart.

Limits of this graph: the edges come from reading the specs, not from building the changes. No edge was derived from the code graph.

## Method and limits

Six reviewers each read one area and wrote one chapter. The lead reviewer reread the cited lines of seven of the nine P1 findings. The index marks which.

- Nothing was built, run or deployed. Every finding is a source trace.
- No finding was reproduced with a request or a test.
- Not read: `platform/src/surfaces.rs`, `platform/src/task_executor.rs`, most of `platform/src/deploy_executor.rs`, `platform/src/bin/sf/`, `ctl/workctl`, `crates/contextctl`, and flowd's merge, push and receipt paths. Each chapter ends with its own list.
- No GitHub issue was changed. No code was changed.

In one sentence: the code does not yet meet the strategic goals, and the first fix is the trailing-slash token mint in Platform's edge.
