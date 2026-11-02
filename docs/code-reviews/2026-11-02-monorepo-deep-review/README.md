# Monorepo deep code review

Status: final, 2 November 2026.

Reviewed revision: `e9ff94649812c1006965bc31faf8910bc24915da` (main, 2 November 2026). Three workers wrote the first pass. A verification pass the same day reread every cited line, checked each product's status in its own documents, and graded the findings against the requirements below. Implementation was not changed. No plan entry was created by the review itself; the owner files the features.

Start with the [finding index](findings.md). The area reports hold the evidence: [ctl and CI](ctl-review.md), [Platform, execution and credentials](platform-review.md), and [product suite](products-review.md). [Coverage](coverage.md) records what was and was not executed. The area reports keep their first-pass severities and remedies as a record. Where they differ from this file or the index, this file and the index win.

## What the review is graded against

This review grades code against requirements already in the canonical documents. It adds none.

1. **The pick order.** Melt, then Platform, then FastEnv, then CI, then Blueprint, then Chord, then Sharp. A blocker takes the rank of what it blocks, so FastEnv's Platform gates run ahead of the rest of Platform. The shortest path to a customer runs through Melt, ctl, CCSD and FastEnv (engineering strategy sections 2 and 5).
2. **A code-aware, resource-minimal SDLC and runtime.** Jobs are scoped by the code graph, a check runs once per input fingerprint, and trees, build outputs, images and volumes are shared copy-on-write. Production workers scale to zero. [docs/technical/code-aware-sdlc.md](../../technical/code-aware-sdlc.md) cites the source of each requirement.
3. **Planner only.** workctl and flowd are paused. Gates are run by hand (strategy section 4, 30 October 2026).
4. **The `sf-*` appliance crates are deprecated.** Their defects are recorded and not fixed. The `sf-deprecation` plan group removes them (strategy section 3).
5. **Demos run on plain HTML with Alpine.js.** Wham is wontfix and stays research (strategy section 5). Plan group `web-reference`.
6. **Buy versus build.** An inert, mature import beats a hand-written copy (strategy section 3).

## Assessment

The sampled products have explicit ownership, protocol and dependency boundaries. The defects sit where one boundary hands off to another, and where resources are allocated before they are measured.

There are **nineteen findings: three P1 and sixteen P2**. P1 means a guarantee is broken on a path that is live today or is the next delivery step. P2 means the defect is narrower, or sits behind a capability that is not yet turned on.

The three P1s are the work. One is a loop finding: the shared compile store is idle for every hand-run gate and host build (RES-01). Two are on the hosted path: snapshot admission buffers whole trees (PLAT-02), and FastEnv frees capacity before cleanup is confirmed (PLAT-05). The appliance's unauthenticated pages and read-only writes (PROD-03, PROD-06) would be P1 in a live product. They are P2 here because the appliance is deprecated and will not be fixed.

The common pattern is a guarantee lost at a handoff. A named action becomes a capability, an approved endpoint is followed through a redirect, an HTTPS authority turns into a port check, a Git mode becomes a plain file, and a kill request is treated as a cleanup. A second pattern is enforcement after allocation: snapshots are measured after buffering, and proxy lines are measured after reading.

The first pass graded security and correctness only. Resource use is now graded too, because it is the product claim (requirement 2). Three resource defects stand out:

- the idle compile store (RES-01);
- three copies of every file on the snapshot path (part of PLAT-02 and PLAT-04);
- per-run Docker objects that a sweep must later find (part of CTL-01 and CTL-02).

Feature adequacy is partial and journey-specific. The code does not yet prove the full onboarding-to-payment journey, browser publication, recovery, protected execution or model quality. Products that disclose their own gaps were not given findings for those gaps.

## Remediation, in pick order

Two tracks run side by side. Loop work serves requirement 2 and does not wait for product work. Product work follows the strategy's pick order. Each item is one feature unless noted. A regression test lives in the package the fix touches, so the package selection runs it. No item adds a loop step that changes neither code nor evidence.

### Loop track

0. **Find out why target directories reached about 800 GB** (`scout-why-rust-target-dirs-reached-800gb`, rank 80). The owner reported it on 2 November 2026. The earlier shared-store fix did not hold in the hand-run loop, and root `AGENTS.md` line 43 steers parallel workers to private target dirs. The scout inventories, assigns gigabytes to causes, and files the remedies. It deletes nothing.
1. **Use the shared compile store for every build** (RES-01). `forge-rustc-cache` is installed at `~/.local/bin`. Only `forgectl run-ci` mounts it (`.forgectl.yaml:83`), and that command is paused. Run `forgectl cache enable` for this repository's worktree folder. Pass the wrapper and store into the hand-run CI-image command in `AGENTS.md`. Proof: a second worktree build of an unchanged tree compiles nothing, measured with the cache's own hit counts.
2. **Measure disk by class on the node** (code-aware SDLC RM-6). The baseline is in the specification, section 5.

The rest of the loop track is the specification's candidate list.

### Product track

| Order | Rank band                            | Feature                                      | Findings                           | What to do                                                                                                                                                                                                                                                                   |
| ----- | ------------------------------------ | -------------------------------------------- | ---------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1     | Melt 100                             | Named-action authorization in melt-ui        | PROD-01                            | Make `execute_action` require `is_action_granted`. Delete Platform's wrapper (`platform/src/surfaces.rs:640`). Keep its regression at `:2821` as the cross-check.                                                                                                            |
| 2     | FastEnv for Platform, 198            | One cleanup helper                           | PLAT-05                            | Keep the charge unless `kill_and_remove` returns `Ok(true)`, at all four callers. This is a precondition of scale-to-zero.                                                                                                                                                   |
| 3     | Platform 200                         | Bounded, single-copy snapshot admission      | PLAT-02, PLAT-04                   | Sum `ls-tree -l` sizes and refuse early. Stream with `git cat-file --batch`. Keep the executable bit. Refuse symlinks, because every snapshot reader needs regular files (`platform/src/blueprint.rs:819`). Store one content-addressed tree that tasks share copy-on-write. |
| 4     | Platform 200 (anomaly)               | Tenant-safe, scrubbed telemetry              | PLAT-06, PLAT-07                   | Put the tenant in the span key and conflict target. One Platform host serves many tenants from one Postgres (`platform/docs/architecture.md:53`, `:472`). Scrub `severity_text`. Do this before `melt-browser-client-telemetry`.                                             |
| 5     | Platform 200                         | Delivery acceptance on the reference web app | gaps                               | `melt-web-reference-app` and `platform-demo-on-web-reference` on plain HTML. Record disk and cold start (specification RM-6, IO-2).                                                                                                                                          |
| 6     | Platform 200, before CCSD activation | One bounded HTTP head reader                 | PLAT-01, PLAT-03, CTL-03           | Copy the `httparse` loop in `crates/fastenv/src/relay.rs:1160-1210`. Pick TLS by scheme, not by port. Only tests may use a plaintext upstream.                                                                                                                               |
| 7     | CI 400                               | ctl Docker API proxy, small fixes only       | CTL-01, CTL-02, CTL-04             | Do this only if the `docker_api` lane resumes. Reserve the quota slot under the existing lock, use `checked_add`, and drain handlers before teardown. CI is moving to fastenv (`ctl-ci-fastenv-backend`), where per-run Docker objects go away.                              |
| 8     | Blueprint 500                        | Refuse upstream redirects                    | PROD-02                            | `redirect: "error"`, as Platform's clients already refuse redirects (`platform/src/dave.rs:396`).                                                                                                                                                                            |
| 9     | Chord 600                            | Single-session membership                    | PROD-04                            | Fix `studio/chord-server-rs` and `studio/server/hub.ts` against one shared vector.                                                                                                                                                                                           |
| —     | Deprecated                           | Appliance                                    | PROD-03, PROD-05, PROD-06, PROD-07 | Resolved by removal (`sf-remove-appliance-crates`, 2 November 2026).                                                                                                                                                                                                                          |

## What reuse and removal the code allows

- **Removable now:** `sf-eval`, `sf-connector` and `sf-notify`, which have no dependents (`sf-remove-unused-crates`).
- **One HTTP head reader instead of three:** `httparse` is already in `Cargo.lock`. FastEnv's relay already uses it with bounds and a deadline.
- **One authorization check instead of two:** melt-ui and Platform's wrapper.
- **One redirect policy:** Platform's.
- **One compile store instead of one `target/` per worktree:** already built (RES-01).

## Recommendations withdrawn by the second pass

- Constrained database roles and transaction threading for PROD-05. This would rewrite a deprecated product.
- "Enforce loopback" for PROD-03. An appliance with a web console listens on the network.
- "Restore symlinks" for PLAT-04. This would break task, deploy and Blueprint.
- "The single-organization topology lowers PLAT-06's exposure." One host serves many tenants.
- A broad delivery-acceptance feature. It is replaced by product item 5.
- "No implementation was shown to be safely removable." See the reuse and removal section above.

## How to use this review

Every finding that will be fixed, and two further issues the reports raise, are filed in the forgectl plan (2 November 2026), with dependency edges listed in the finding index. The [finding index](findings.md) names the feature for each. Features are in the group `deep-review-remediation`, except the two flowd features, which are in `consumer-findings` as the root `AGENTS.md` requires for harness defects. Each carries criteria, a test plan with a defeat run, and a handoff that names files and lines.

1. Work them in plan order (`forgectl show --ready`). Ranks follow the strategy's pick order.
2. A **Gate** finding is a feature that the enabling feature depends on. Add the dependency when the enabling feature is filed: CCSD activation for `ccsd-proxy-https-by-scheme-and-framing`, the `docker_api` lane for the two ctl features, approving a remote Blueprint upstream for `blueprint-engine-refuses-upstream-redirects`, and collaborative Chord for `chord-single-session-membership`.
3. The appliance findings are not filed. `sf-remove-appliance-crates` resolves them.
4. When a feature merges, record its merge commit in the finding index.

## Method and limits

Three workers read the canonical documents and traced entry points through implementation and tests. They reproduced defects where it was safe. A verification pass reread every cited line and checked each product's status in its own documents. Evidence is developer-host advisory evidence. No full CI-image run, protected host, live database journey, deployment or vulnerability scan was done. [coverage.md](coverage.md) has the detail.
