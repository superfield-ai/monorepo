# Open GitHub issues and the plan

Revision reviewed: `d7a479d2` on `main`. GitHub repository: `superfield-ai/monorepo`. Review date: 11 November 2026. GitHub was read only.

## Verdict

- No open GitHub issue should stay open. 19 are stale, 3 are done, 1 is a latent gap on a crate with no caller, 1 is a live docs defect.
- The forgectl plan has zero open features. The canonical documents still name unbuilt work. Nothing tracks that work anywhere.
- The plan shows every stage group as merged, through the expert model (M9). The strategy still calls M0 "a local development prototype" (`docs/engineering-strategy.md:785`).
- The Stage 3 release barrier merged with 0 of 4 checklist items ticked. The Stage 6 feature merged with a CI record of zero tests.
- All 20 features named by the 2 November review are merged. Each has a merge commit.

## The two-tracker problem

The rule. `docs/engineering-strategy.md:49` says "There are no pull requests and no issues. The forge is `forgectl`: its plan is the tracker". Line 759 refuses to "Open pull requests or issues on GitHub".

The fact. `gh issue list --state open` returns 24 issues. `gh pr list --state open` returns none. The GitHub API reports `open_issues_count: 24`.

How stale the GitHub tracker is:

| Measure                                          | Value                       | Source                                                 |
| ------------------------------------------------ | --------------------------- | ------------------------------------------------------ |
| Last edit of the Plan issue (199)                | 15 August 2026, 88 days ago | `updatedAt`, plus "Last replanned: 2026-08-15" in body |
| Last activity on any open issue                  | 21 August 2026, 82 days ago | the Tier-1 graders issue (866) `updatedAt`             |
| Plan issue body size                             | 148,803 bytes               | `jq -r .body` piped to `wc -c`                         |
| Entries in the Plan issue body                   | 211                         | `rg -c '^- #[0-9]+'`                                   |
| Entries marked "✓ (completed)"                   | 118                         | `rg -c '✓ \(completed\)'`                              |
| Entries not marked completed                     | 93                          | 211 less 118                                           |
| Of those 93, issues that GitHub shows closed     | 74                          | `comm` of the entry list against the open issue list   |
| Of those 93, issues still open                   | 19                          | same                                                   |
| Open issues that the Plan issue body never lists | 5 (199, 848, 883, 901, 909) | same                                                   |
| Timeline events on the Plan issue                | 51, last on 8 August 2026   | `gh api .../issues/199/timeline`                       |
| Issues created after 30 September 2026           | 19, all on 13 October 2026  | `gh api search/issues ... created:>2026-09-30`         |
| Issues or PRs touched after 13 October 2026      | 0                           | `gh api search/issues ... updated:>2026-09-30`         |

Findings:

1. The GitHub plan is wrong about itself. It lists 74 closed issues as outstanding work. Nobody edits it.
2. The "no issues" rule was broken once after the layout decision of 30 September 2026. Issues 922 to 940 were created on 13 October 2026. They were closed the same day. PLAUSIBLE: the sentence at line 49 may have been written after that date. I did not check the blame of that line.
3. The 24 open issues are leftovers from before the rule. No plan feature covers closing them. A reader of GitHub sees an active backlog for a product that was deleted.
4. The forgectl plan reports "0 of 1206 features in the plan (1206 archived)". `forgectl show --all --json` gives 1146 merged, 60 wontfix, 74 groups, all complete. The tracker of record says the work is finished.
5. Two complete groups have no release tag: `control-flow` at `dc3957a1` and `product-flows` at `fe5ccc1b` (`release_due` in `forgectl show --json`).

Documents in the repository that still point at the GitHub plan:

- `docs/tracker-sync-design.md:11-12` says "Today, Plan state lives _only_ as markdown in a single GitHub issue body (issue #199)". That is false at this revision. Lines 56 and 216 cite `packages/github/client.ts`. The `packages` directory does not exist.
- `blueprint/rules/implementations/rs/state-machine-rs.yaml` has 82 lines that run `gh issue` or `gh pr` against an "Implementation Plan issue". `blueprint/rules/implementations/rs/process-rs.yaml:14-17` defines that issue as the global tracker. PLAUSIBLE: these rules target Blueprint consumer projects. I did not check whether any document exempts this repository from them. The strategy runs the opposite process.
- `.agents/agent-warnings.md:10` and `:35` cite `crates/sf-loop/src/handle.rs` and `.github/workflows/rust.yml`. Both are gone. The file says "Never delete entries". `scripts/check-doc-conformance.sh` asserts on the file.
- The installed `superfield-workflow` skills still offer a GitHub PLAN issue mode. They live outside this repository. I did not read them.

## Issue-by-issue table

Classes: STALE, DONE-IN-CODE, LIVE GAP, SUPERSEDED BY PLAN, OWNER DECISION. No open issue has a linked pull request (`closedByPullRequestsReferences` is empty on all 23).

Removal evidence used below:

- `ls .github` fails. Commit `6876b134` (19 October 2026) is "ci: retire every GitHub Actions workflow".
- `crates/` holds only `contextctl`, `fastenv`, `flow`, `flow-model`, `nexum`, `sharp`. `crates/sf-eval`, `sf-db`, `sf-serve`, `sf-loop`, `sf-cli` are missing. Commits `755c6ec9` and `b0bf2250` (2 November 2026) removed them.
- `packages/` is missing. Commit `73137b4f` (30 September 2026) is "Delete the retired TypeScript layer".
- `crates/nexum/migrations/` is missing. Commit `c07ebc36` (1 October 2026) replaced the numbered chain with one seed.
- `k8s/`, `scripts/required-status-contexts.txt`, `scripts/feature/update-plan.sh`, `scripts/ci/ops-test-setup.sh` are missing.

| Issue                                            | Class                       | Evidence                                                                                                                                                                                                                                                                                                         | Disposition                                                                                     |
| ------------------------------------------------ | --------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------- |
| the GitHub Plan issue (199)                      | STALE, needs OWNER DECISION | See the table above. 74 closed issues listed as outstanding. Last edit 15 August 2026.                                                                                                                                                                                                                           | Close as stale. The owner must do it, because the strategy forbids agents from touching issues. |
| nexum migration numbering seam (914)             | STALE                       | Asks for placeholder files `0004` to `0007` under `crates/nexum/migrations/`. The directory is gone. Its test plan runs `bun packages/db/migrate.ts up`. The strategy's "Database migration policy" keeps one seed.                                                                                              | Close as stale.                                                                                 |
| the plan-size blocker (909)                      | DONE-IN-CODE, moot          | Its own comment of 8 August 2026 reports "261,921 → 178,760 bytes". The body is 148,803 bytes today. Its one criterion, "no longer reproduces", was met 95 days ago. Nothing closed it.                                                                                                                          | Close as done.                                                                                  |
| gitignore the agents cache (908)                 | DONE-IN-CODE                | `.gitignore:26` is `.agents/cache/`. `git ls-files .agents` still lists both `.md` files. Criterion 7 wants a step in `.github/workflows/build.yml`. That file cannot exist.                                                                                                                                     | Close as done.                                                                                  |
| the eval secret blocker (901)                    | STALE                       | Wants `SF_LLM_API_KEY` for `eval-tier2-nightly.yml`. The workflow is deleted. `sf-eval` is deleted. `rg SF_LLM_API_KEY` finds only a shell gate, its self-test, and documents. The plan feature `monorepo-nightly-evals-and-release-publish` is wontfix.                                                         | Close as stale.                                                                                 |
| cargo target-dir tilde fix (900)                 | DONE-IN-CODE                | `.cargo/config.toml:5` is `target-dir = "target/cli"`. `.gitignore:23` is `target/`. Both workflows it edits are deleted.                                                                                                                                                                                        | Close as done.                                                                                  |
| nexum standalone packaging (898)                 | STALE, contradicts strategy | Wants `k8s/nexum/*.yaml`, a k3s NetworkPolicy test, and `.github/workflows/nexum-release.yml`. The strategy says "Melt does not target Kubernetes" (line 700). It refuses new workflows (line 760).                                                                                                              | Close as stale.                                                                                 |
| nexum generic typing (897)                       | STALE                       | Its proof runs in "the required embedder-coverage CI job". That job is deleted. No caller needs a non-engineering vocabulary.                                                                                                                                                                                    | Close as stale.                                                                                 |
| nexum caller-supplied embeddings (896)           | STALE                       | Needs a migration under the missing directory. Its last test waits on the CRM eval harness (891). Its proof names `.github/workflows/embedder-coverage.yml`.                                                                                                                                                     | Close as stale.                                                                                 |
| nexum sensitivity tier and encryption hook (895) | STALE, orphan work          | `rg -i 'sensitivity\|encrypt' crates/nexum` finds nothing. The gap is real in the abstract. No program stores data through nexum. Criterion 6 names the missing migrations directory.                                                                                                                            | Close as stale. See the nexum section.                                                          |
| nexum delete, retention, legal hold (894)        | STALE, orphan work          | `rg -i 'purge\|legal_hold\|retention\|worm' crates/nexum` finds nothing. The only `DELETE` statements are in `merge_deployment_nodes.rs:215` and `:219`. No program stores data through nexum.                                                                                                                   | Close as stale. See the nexum section.                                                          |
| nexum tenant hard boundary (893)                 | LIVE GAP, latent            | `EdgeSemanticOptions` has no `workspace_id` (`crates/nexum/src/query.rs:559-569`). Its SQL filters on `corpus_id` only (`query.rs:633-635`). The other four option structs carry `workspace_id` (`query.rs:107,120,134,150`). No crate calls the function.                                                       | Close the issue. Re-file one narrow feature if nexum is kept. See the nexum section.            |
| nexum network service boundary (892)             | STALE                       | Every criterion names `crates/sf-serve/tests/nexum_http_integration.rs`, `packages/control/tests/e2e/nexum_http.test.ts`, or `scripts/required-status-contexts.txt`. All are missing.                                                                                                                            | Close as stale.                                                                                 |
| nexum CRM retrieval eval harness (891)           | STALE, off path             | Proof runs in the deleted `embedder-coverage.yml`. "CRM-shaped" serves an external consumer that no canonical document names.                                                                                                                                                                                    | Close as stale.                                                                                 |
| nexum storage-topology ADR (890)                 | STALE                       | Criteria 2 to 5 run `cargo test -p sf-db`. `sf-db` is deleted. `docs/adr-nexum-storage-topology.md` does not exist. Criterion 1 passes on `grep -c '^## '` returning 3, which tests headings, not content.                                                                                                       | Close as stale.                                                                                 |
| the runner disk blocker (883)                    | STALE, SUPERSEDED BY PLAN   | Blames a self-hosted Actions runner. No workflow exists. The cause it names is fixed (`.cargo/config.toml:5`). The disk problem returned in another form. The plan handled it: `scout-why-rust-target-dirs-reached-800gb`, `loop-shared-compile-store-for-hand-runs`, `node-disk-ledger-and-budget`, all merged. | Close as stale.                                                                                 |
| trust dashboard seams scout (872)                | STALE                       | Stubs a route in `crates/sf-serve/src/routes/studio.rs` and a function in `sf-db`. Both crates are deleted.                                                                                                                                                                                                      | Close as stale.                                                                                 |
| Tier-1 grader fixture scout (871)                | STALE                       | Targets `crates/sf-eval` and a "required-job" seam in Actions. Both are gone.                                                                                                                                                                                                                                    | Close as stale.                                                                                 |
| Forge self-fix metric (868)                      | STALE                       | Computes over `forge.validation_runs` and `sharp.episodes` through `sf-db`. The appliance schema owner is deleted.                                                                                                                                                                                               | Close as stale.                                                                                 |
| Studio trust dashboard (867)                     | STALE                       | Its test is `packages/control/apps/tests/component/trust-dashboard.test.tsx`. `packages/` is deleted. `docs/eval-design.md:3` marks the runner "Removed, 2 November 2026".                                                                                                                                       | Close as stale.                                                                                 |
| Tier-1 graders in PR CI (866)                    | STALE, contradicts strategy | Wants `.github/workflows/eval-tier1.yml` as a required PR job. There are no workflows. There are no pull requests.                                                                                                                                                                                               | Close as stale.                                                                                 |
| ICP-fidelity eval scenario (865)                 | STALE                       | Adds `evals/scenarios/icp-fidelity/` for the `sf-eval` runner. `evals/README.md:3` says the runner is deleted. The scenario backs a PRD metric for the appliance.                                                                                                                                                | Close as stale.                                                                                 |
| criterion verdicts on project pages (862)        | STALE                       | Changes `superfield page project` and the `sf-db` renderer. Its three criteria run `cargo nextest run -p sf-db`. The crate and the binary are deleted.                                                                                                                                                           | Close as stale.                                                                                 |
| the run-manifest ADR decision (848)              | LIVE GAP, docs versus code  | The body promised the default "no" would be "auto-applied" after 7 days. It was filed 2 July 2026. It is still open after 132 days. The ADR was never corrected. See "Blockers and decisions".                                                                                                                   | Close the issue. Re-file as a forgectl feature in the `fastenv` group.                          |

Adversarial notes on the issues as written:

- The three blockers (883, 901, 909) share one acceptance criterion: "Blocker ... no longer reproduces". Their one test is "Re-run the auto loop step". That loop no longer exists. The criteria cannot be run by anyone.
- The run-manifest decision (848) has "TBD" for motivation, behaviour, scope, criteria, and test plan.
- Many criteria test file presence, not behaviour. Examples: `grep -c '^## '` in the storage ADR issue (890), `grep -n 'nexum' scripts/required-status-contexts.txt` in the network boundary issue (892).
- The whole nexum cluster serves "an external, non-monorepo consumer" (Plan issue body, phase "Nexum external product surface"). The strategy's path to a customer runs through Melt, ctl, CCSD and FastEnv. The cluster is off that path.
- The eval and trust dashboard issues (865 to 872) measure the appliance loop. The strategy deprecated the appliance (`docs/engineering-strategy.md:186`).

## The nexum cluster

Who consumes nexum. `rg -n 'nexum' --glob Cargo.toml` finds three places: the workspace member list (`Cargo.toml:5`), the workspace dependency table (`Cargo.toml:71`), and nexum's own dev-dependency on itself (`crates/nexum/Cargo.toml:42`). No other crate depends on it. `rg -n 'nexum' --glob '*.rs'` outside the crate finds only strings in fastenv and melt test helpers. Nexum is 4,895 lines with zero callers.

Does the cluster serve a milestone. No. The appendix table (M0 to M9, `docs/engineering-strategy.md:770-783`) has no knowledge graph or retrieval deliverable. M4 names "grounded rule retrieval". That is Blueprint's own evaluator. Blueprint does not link nexum.

Is the security content a live gap:

| Issue                                  | Code fact                                                                                                   | Live gap in code with consumers |
| -------------------------------------- | ----------------------------------------------------------------------------------------------------------- | ------------------------------- |
| tenant hard boundary (893)             | True for one query. `edge_semantic_search` has no workspace filter (`query.rs:633-635`).                    | No. Nothing calls it.           |
| tenant hard boundary (893), dedup part | Weaker than claimed. Dedup looks up by `doc_id` (`ingest.rs:254`). A document row belongs to one workspace. | No.                             |
| delete, retention, legal hold (894)    | True. No purge path exists.                                                                                 | No. Nothing stores data in it.  |
| encryption at rest hook (895)          | True. No tier column, no transform hook.                                                                    | No. Nothing stores data in it.  |

PLAUSIBLE on the dedup row: the issue claims a cross-workspace hash oracle. I read the lookup query only. I did not trace whether one `doc_id` can be reached from two workspaces.

The larger defect is in the canonical documents:

- `docs/engineering-strategy.md:165` lists nexum among "Superfield libraries" because "each is a hard part used beyond one app". It is used by no app.
- `docs/engineering-strategy.md:113` makes `monorepo/nexum` the owner of "Retrieval and knowledge graph". No product asks it for either.
- The plan still spent work on it after the appliance was removed. `nexum-runtime-signal-deployment-node-unique` and `nexum-merge-duplicate-deployment-nodes` merged in the `deep-review-remediation` group. `git log -- crates/nexum` shows four commits after the removal commit `944807ba`.
- The `ci` gate runs `cargo test -p nexum` and carries about 90 MB of embedding weights in the CI image for it (`docs/engineering-strategy.md:297,320`).

Recommendation. Close all ten nexum issues. Ask the owner one question: keep nexum or delete it. If kept, file one feature that adds `workspace_id` to `EdgeSemanticOptions`. The plan has no `nexum` group. Past nexum features sat in `ci-first`, `platform`, `sf-deprecation`, and `deep-review-remediation`. A new one needs a group.

## Blockers and decisions

**The plan-size blocker (909).** Moot. The plan moved to forgectl. The body is 113,341 bytes under the cap. The script it blames, `scripts/feature/update-plan.sh`, is not in this repository. The issue records one real lesson: the script "prints the `gh` error but exits 0". That defect lives in the `superfield-ai/prompts` tooling. I did not check it.

**The eval secret blocker (901).** Moot. The workflow, the runner crate, and the smoke script (`scripts/eval-tier2-nightly-dispatch-smoke.sh`) are all gone. Two leftovers remain on `main`:

- `scripts/ci-gates.sh:309-313` runs `tests/eval-tier2-nightly-gate-selftest.sh` in every fast gate. The gate script's own header says "the sf-eval crate that defined it is removed" (`scripts/eval-tier2-nightly-gate.sh:5`). The fast gate tests a gate that has no subject.
- `docs/engineering-strategy.md:248` says "The Forge's own Tier-2 evaluation is separate product code that reads `SF_LLM_API_KEY`". No product code reads it.

**The runner disk blocker (883).** Moot as written. There is no Actions runner. The underlying failure, build output filling a disk, came back in October at 800 GB (`docs/code-reviews/2026-11-02-rust-target-dirs-800gb.md`). The plan tracked that one. The GitHub issue was never updated or closed.

**The run-manifest ADR decision (848).** The question is moot. The defect it found is live.

- The issue asked whether to wire `fastenv run-manifest` into CI. Its default answer was no, plus "correct the ADR/README language to state the executor is implemented but not yet load-bearing".
- `docs/adr-ci-execution-manifest.md:131` still says "The whole decision has shipped and merged; nothing here is open follow-up".
- `docs/adr-ci-execution-manifest.md:104` still claims "One source of truth runs identically in dev and appliance CI".
- No gate runs `run-manifest`. `rg 'run-manifest'` finds it only in fastenv's own source, tests, and documents. `.forgectl.yaml` does not name it.
- The only wiring is a lint. `scripts/ci-gates.sh:432` runs `lint-manifest` on `crates/fastenv/docs/examples/monorepo-ci.manifest.json`. That example names four jobs: `build`, `rust-workspace-tests`, `rust-db-tests`, `doc-conformance`. They mirror the deleted workflows. PLAUSIBLE: the example no longer matches what `scripts/ci-gates.sh` runs. I compared job names only.
- The executor's failure path is still proven only by a mock. `FakeSubstrate` is at `crates/fastenv/src/ci_executor.rs:556`.
- The ADR's "Related" line names `.github/workflows/` (line 6). It speaks of "the appliance" throughout (lines 12, 39, 46). The adapter it lists as delivered, `ci_import.rs`, converts workflow files that this repository no longer has.

The real source of truth for CI is `scripts/ci-gates.sh`. The ADR says it is the manifest. One of them must change.

## Strategy items with no open plan feature

The plan has no open feature at all. Every item below is therefore untracked. Each row cites a canonical document that says the work is not done.

| Item                                              | Evidence that it is not done                                                                                                                                                  | What the plan shows                                                                                                                        |
| ------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| A real payment provider                           | `platform/docs/billing.md:80`: "The real provider is still to be chosen. The mock is the only implementation".                                                                | `platform-payment-provider-decision` is wontfix. `platform-payg-checkout` is merged. No customer can pay.                                  |
| Stage 3 exit on deployed infrastructure (M1B, M2) | The strategy exit says "pass on deployed infrastructure" (line 705). `platform/docs/architecture.md:353`: "No deployed workload was observed".                                | `platform-hosted-ingress-acceptance` is merged (`86146dac`). `forgectl show-feature` prints "0/4 complete" for its checklist.              |
| A hosted Platform at `app.superfield.co`          | Strategy line 29: "Not real yet: Everything hosted". Line 785: "M0 is implemented only as a local development prototype".                                                     | No feature names a production host, DNS, or an operator runbook for it. I searched feature ids only.                                       |
| Protected flowd install and signed receipt (M5)   | Strategy line 711: "The signed receipt and the protected install remain". `platform/docs/architecture.md:283`: "Not proven yet. No protected flowd is installed".             | `signed-receipts`, `protected-install-profile`, `flowd-v2-peer-receipts-protected-push` are merged. The owner waived the proof (line 279). |
| CCSD milestones M2 to M6                          | Strategy line 34: the shipped binary "attaches no runtime". "Milestones M0 to M6 are not complete". `ccsd/crates/core/src/bin/ccsd.rs:14` confirms the `Unavailable` default. | The `ccsd` group is complete: 9 merged, 1 wontfix. `ccsd-github-app-wire-adapter` (a real provider) is wontfix.                            |
| Blueprint audits on a deployed Platform (M4)      | `platform/docs/architecture.md:309`: "no deployed Platform runs Blueprint audits".                                                                                            | `platform-blueprint-audit` is merged.                                                                                                      |
| A trained expert model (M9)                       | Strategy line 35: "No training dataset, no trained model, and no approved real upstream".                                                                                     | `stage-6-expert-model` is complete. `platform-expert-model` shows "CI: green=false collected=0 executed=0 (sha=none)".                     |
| Dave's real model provider routing                | Strategy line 197: "Which providers it routes to is still open".                                                                                                              | No feature. Needs the owner.                                                                                                               |
| The nightly full CI backstop                      | The wontfix feature's own text: "Scoped merges are landing with no backstop evidence".                                                                                        | `nightly-full-never-ran-flowd-schedule` is wontfix. PLAUSIBLE: I did not read its closing note.                                            |
| Nightly live evals and release publish            | Strategy line 248: "nothing runs it on a schedule".                                                                                                                           | `monorepo-nightly-evals-and-release-publish` is wontfix.                                                                                   |
| Tests that no gate runs                           | Strategy line 493: "Nothing runs Studio's TypeScript and Playwright suites, Wham's wasm32 build and size check, the cdp-runner browser tests".                                | No open feature. PLAUSIBLE: `ci-image-wasm-toolchain-for-browser-tests` is merged. The line may be stale instead.                          |
| Release tags for two complete groups              | `forgectl show --ready`: "RELEASE DUE: 2 complete group(s) without a release tag on main".                                                                                    | `control-flow` and `product-flows`. No feature. One command each.                                                                          |
| Closing the GitHub tracker                        | 24 open issues. Strategy line 497: "Branch protection on GitHub may still require checks from the deleted workflows".                                                         | No feature. Needs a repository admin.                                                                                                      |
| A PRD that matches the product                    | `docs/prd.md:13` defines "the Forge" as the installation root. Line 70 gives the partner a "customer appliance" fleet. The strategy sells a hosted Platform.                  | No feature rewrites or retires `docs/prd.md`.                                                                                              |
| Keep or delete nexum                              | See the nexum section.                                                                                                                                                        | No feature. Needs the owner.                                                                                                               |
| The paused loop                                   | Root `AGENTS.md`: "The loop is paused". Strategy section 4, "Planner only, decided 30 October 2026".                                                                          | No feature states the condition that resumes `workctl`.                                                                                    |

The pattern. Acceptance features closed on fixture-tier or test-host proof. The documents kept the stronger wording. The gap between the two has no owner in the plan. A plan with zero open features cannot be the handoff that section 7 requires.

Items the task named that I found closed, not open:

- FastEnv decisions OD-1 to OD-4 are decided (`crates/fastenv/docs/architecture.md:294`, 20 October 2026).
- The eBPF guest program is dropped by decision. `fastenv-ebpf-program` is wontfix. `fastenv-ebpf-extension-disposition` calls it "obsolete". The strategy still orders "replace the placeholder eBPF program" (line 712).
- The M8 surface work is merged at fixture tier: `platform-surface-publication`, `platform-authorized-api-catalog`, `studio-vamp-checks`, `wham-ship-stoppers`.

## Status of the 2 November remediation features

Source: the "Plan feature" columns of `docs/code-reviews/2026-11-02-monorepo-deep-review/findings.md`, plus its dependency edges. Status from `forgectl show --all --json`. Commit from `git log --grep "merge: <id>"`.

| Feature                                                   | Finding           | Status | Group                     | Merge commit |
| --------------------------------------------------------- | ----------------- | ------ | ------------------------- | ------------ |
| `loop-shared-compile-store-for-hand-runs`                 | RES-01            | merged | `deep-review-remediation` | `6e65fb83`   |
| `platform-single-copy-bounded-source-admission`           | PLAT-02, PLAT-04  | merged | `deep-review-remediation` | `26f58a71`   |
| `fastenv-confirm-cleanup-before-release`                  | PLAT-05           | merged | `deep-review-remediation` | `7f87fe0e`   |
| `melt-ui-named-action-authorization`                      | PROD-01           | merged | `deep-review-remediation` | `795802bc`   |
| `anomaly-tenant-safe-scrubbed-telemetry`                  | PLAT-06, PLAT-07  | merged | `deep-review-remediation` | `2e89071b`   |
| `ccsd-proxy-https-by-scheme-and-framing`                  | PLAT-01, PLAT-03  | merged | `deep-review-remediation` | `cbc23f58`   |
| `ctl-docker-api-bounded-requests`                         | CTL-03, CTL-04    | merged | `consumer-findings`       | `56f6c1d0`   |
| `ctl-docker-api-admission-and-teardown`                   | CTL-01, CTL-02    | merged | `consumer-findings`       | `e0b1cd09`   |
| `blueprint-engine-refuses-upstream-redirects`             | PROD-02           | merged | `deep-review-remediation` | `7ae5cade`   |
| `chord-single-session-membership`                         | PROD-04           | merged | `deep-review-remediation` | `1a76d974`   |
| `sf-remove-appliance-crates`                              | PROD-03, 05 to 07 | merged | `sf-deprecation`          | `b0bf2250`   |
| `nexum-runtime-signal-concurrent-insert-scout`            | other issue       | merged | `deep-review-remediation` | `bb9d0b0f`   |
| `docs-reconcile-status-tables-and-architecture-summaries` | other issue       | merged | `deep-review-remediation` | `a5d0255d`   |
| `scout-why-rust-target-dirs-reached-800gb`                | other issue       | merged | `deep-review-remediation` | `a284cbb2`   |
| `melt-browser-client-telemetry`                           | dependency edge   | merged | `web-reference`           | `d71f5106`   |
| `melt-web-reference-app`                                  | dependency edge   | merged | `web-reference`           | `c3184397`   |
| `blueprint-web-rules`                                     | dependency edge   | merged | `web-reference`           | `784f7578`   |
| `nexum-off-sf-db`                                         | dependency edge   | merged | `sf-deprecation`          | `ab3c0b30`   |
| `sf-remove-unused-crates`                                 | dependency edge   | merged | `sf-deprecation`          | `8aabb46e`   |
| `ctl-agent-sandbox-on-fastenv`                            | unwired edge      | merged | `stage-4-ci-tasks`        | `73aba966`   |

Notes:

- All but the last merged on 2 November 2026, the day the findings were filed. The last merged on 3 November 2026.
- I spot-checked one fix in code. CTL-04 is fixed: `ctl/crates/flowd/src/docker_api/http.rs:270` uses `checked_add`. I did not verify the other nineteen in code.
- `docs-reconcile-status-tables-and-architecture-summaries` merged. The strategy's status section is still stale. See below.

Canonical document statements that are wrong at this revision:

| Location                                | Statement                                                                                    | Fact                                                                    |
| --------------------------------------- | -------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------- |
| `docs/engineering-strategy.md:24`       | "`platform-hosted-ingress-acceptance`, the release barrier, is open"                         | Merged on 19 October 2026 (`86146dac`).                                 |
| `docs/engineering-strategy.md:33`       | FastEnv "Not real yet": "Open decisions OD-1 to OD-4", "eBPF guest program is a placeholder" | Decided on 20 October 2026. The eBPF feature is wontfix.                |
| `docs/engineering-strategy.md:712`      | "Settle OD-1 to OD-4, replace the placeholder eBPF program"                                  | Same.                                                                   |
| `docs/engineering-strategy.md:696-726`  | Stages 3 to 6 carry no "Exit met" line. Stages 1 and 2 do.                                   | The plan shows all four stage groups complete.                          |
| `docs/engineering-strategy.md:785`      | "M0 is implemented only as a local development prototype"                                    | Contradicts the plan. One of the two is wrong.                          |
| `docs/engineering-strategy.md:248`      | Tier-2 evaluation "is separate product code that reads `SF_LLM_API_KEY`"                     | The product code is deleted.                                            |
| `docs/engineering-strategy.md:165`      | nexum is a hard part "used beyond one app"                                                   | Zero consumers.                                                         |
| `docs/engineering-strategy.md:49`       | "There are no pull requests and no issues"                                                   | 24 open issues.                                                         |
| `docs/adr-ci-execution-manifest.md:131` | "nothing here is open follow-up"                                                             | `run-manifest` runs in no gate.                                         |
| `docs/tracker-sync-design.md:11-12`     | Plan state lives only in the GitHub issue                                                    | The plan is in forgectl.                                                |
| `docs/prd.md:13`                        | The product is the on-premises Forge                                                         | The strategy sells a hosted Platform. The appliance crates are deleted. |

## What I did not check

- I did not run cargo, docker, or any test. Every "merged" status is the plan's word plus a commit subject.
- I did not verify in code that nineteen of the twenty remediation features fixed their findings.
- I read only the first 100 timeline events of the Plan issue (199). The API returned 51.
- I did not read closed issues or closed pull requests, apart from counting 19 created on 13 October 2026.
- I did not check GitHub branch protection settings. That needs admin scope.
- I did not read the `superfield-ai/prompts` tooling or the installed skills that still support a GitHub PLAN issue.
- I searched plan feature ids by keyword to find coverage. A feature with an unrelated id could cover an item I listed as untracked. With zero open features that cannot change the finding.
- I did not read the full handoff of each acceptance feature. I read two: `platform-hosted-ingress-acceptance` and `platform-expert-model`.
- I did not confirm whether Blueprint's process rules bind this repository.
- I compared the fastenv example manifest to the gates by job name only.
