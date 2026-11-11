# Strategic goals

Question: does this code achieve the strategic product goals?

Answer: no, not yet. The foundation is real. The product is not deployed, not paid for, and not proven past fixtures.

This chapter joins the goal gradings of chapters 3 to 8. Each claim cites the chapter that holds the evidence.

## Which goals

The repository states two sets of goals. They do not agree.

- **`docs/prd.md`** describes the Forge, an on-prem appliance with a company brain, a Studio control panel and outcome-level approval.
- **`docs/engineering-strategy.md`** describes Platform, a hosted service at `app.superfield.co`. Section 1 calls it the first customer of the suite. The appendix lists milestones M0 to M9.

The appliance crates were removed on 2 November 2026 (`sf-remove-appliance-crates`, commit `b0bf2250`). No code in the repository implements the Forge PRD. This review therefore grades against the strategy and `platform/docs/prd.md`. The root PRD is a finding in itself: see "The document problem" below.

## The one idea, tested

Section 1 of the strategy makes three claims.

| Claim                                                           | Verdict | Evidence                                                                                                                                       |
| --------------------------------------------------------------- | ------- | ---------------------------------------------------------------------------------------------------------------------------------------------- |
| Platform is built **on** Melt                                   | Partly  | Platform links twelve Melt crates. It links none of `melt-worker`, `melt-flow`, `melt-inference` or `melt-etl`, about 30,000 lines. Chapter 4. |
| Platform is built **with** forgectl, workctl and flowd          | Partly  | forgectl plans. workctl and flowd are paused since 30 October 2026. About 26% of ctl's 362,000 lines serve the planner. Chapter 5.             |
| Platform **offers** audits, tasks, CI, credentials, hosting, UI | No      | Each offer exists as a request type. None has run against a real executor in a Platform test. Chapter 3.                                       |

## Milestones

"Proven" means a test executes the real binary against real dependencies. "Fixture" means the test passes against a fake or a loopback stand-in. "Absent" means no code.

| Milestone                  | Grade            | What the evidence is                                                                                                                                                                                                    | Chapter |
| -------------------------- | ---------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------- |
| Local Git forge (M0)       | Proven           | Real binary, real Postgres, real Git round trip                                                                                                                                                                         | 3       |
| Agent onboarding (M1)      | Proven, one hole | The claim flow is proven. CCSD keys live in memory only. A daemon restart destroys them, and the CLI falls back to a key held outside CCSD. "CCSD-backed" is true only until a restart.                                 | 3, 6    |
| Usage billing (M1B)        | Fixture          | The ledger is proven. The payment provider is a mock in shipped code (`platform/docs/billing.md:80`). The provider decision feature is wontfix.                                                                         | 3, 8    |
| Hosted Git ingress (M2)    | Fixture          | The exit asks for abuse and size tests "on deployed infrastructure". The suite runs on a loopback `melt deploy` with no abuse or size case. `platform/docs/architecture.md:353` says no deployed workload was observed. | 3, 8    |
| Service requests (M3)      | Proven in part   | Idempotent requests and SHA pinning are tested. The product acceptance tests set `via_public_api: true` as a constant.                                                                                                  | 3       |
| Blueprint audit (M4)       | Stub             | The deterministic evaluator runs one check, `retired-terms`, that covers zero rules                                                                                                                                     | 7       |
| CI and forge (M5)          | Unproven         | Five of fifteen v2 RPCs answer `unimplemented`. The receipt key is a developer-owned file. The push key is 0 bytes. A feature merged today shows `CI: green=false collected=0 executed=0`.                              | 5       |
| On-demand tasks (M6)       | Fixture          | All 44 FastEnv tests that run a job in real namespaces are listed in `ci/not-run-in-ci.tsv`. The durable `fastenv serve` enrolls nobody, so Platform cannot get a lasting token.                                        | 6       |
| App hosting (M7)           | Fixture          | The OCI launcher is real code. Its 30 root tests never run in CI.                                                                                                                                                       | 4       |
| Generative company UI (M8) | Fixture          | The Rust Chord server is tested. Platform's runtime does not use it. The Rust Vamp gate does not validate the schema.                                                                                                   | 7       |
| Expert model (M9)          | Absent           | No dataset and no model. The feature `platform-expert-model` is marked merged with no CI result.                                                                                                                        | 8       |

Stages 3 to 6 have no "Exit met" line in the strategy. The plan shows all four stage groups complete. One of the two is wrong.

## The plan says the work is done

`forgectl show --ready` reports 0 ready features. All 1206 are archived: 1146 merged and 60 wontfix. All 74 groups are complete.

The strategy and the product documents still name work that no feature holds. Chapter 8 lists sixteen items. The ones on the path to a customer are:

1. A real payment provider.
2. A deployed Platform at `app.superfield.co`: no host, DNS or runbook feature.
3. The Stage 3 exit on deployed infrastructure.
4. A protected flowd install and a receipt signed by a key the developer does not own.
5. CCSD milestones M2 to M6, including durable keys and a real provider adapter.
6. The condition that resumes the paused loop.

The strategy says the plan is the only tracker. A tracker with nothing open says the product is finished. It is not. This is the plan finding (PLAN-1) in the index.

## Orphans

These have no consumer on the path to a customer.

| Code                              | Size                         | State                                                                   |
| --------------------------------- | ---------------------------- | ----------------------------------------------------------------------- |
| Nexum                             | 4,895 lines                  | No crate depends on it. Ten open GitHub issues propose extending it.    |
| Sharp                             | About 14,900 of 17,303 lines | Only `symbol-selection` is used, by `ci/select-packages.sh`             |
| Wham                              | About 38,800 lines           | Research, wontfix                                                       |
| TypeScript Studio                 | About 9,300 lines            | Not in any gate                                                         |
| `evals/`                          | 503 lines                    | The runner was deleted. A self-test for it still runs in the fast gate. |
| FastEnv command-line modules      | 20,955 lines in 28 modules   | Reachable only from the command line or tests                           |
| Melt worker, flow, inference, ETL | About 30,000 lines           | Tested. Platform does not link them.                                    |
| flowd v2, workctl                 | Most of ctl's other 74%      | Paused                                                                  |

The strategy's section 8 refuses to carry work that does not serve the path. Each orphan needs one of three decisions: name its consumer, move it behind a feature flag, or delete it.

## The document problem

The canonical documents disagree with the code in ways that mislead a planner.

- `docs/prd.md` describes the removed appliance.
- The status table in section 2 of the strategy is stale for FastEnv, CCSD, ctl, studio and Wham. Chapters 5, 6 and 7 list each row.
- Section 3 says there are no GitHub issues. There are 24.
- Line 24 says `platform-hosted-ingress-acceptance` is open. It merged on 19 October 2026.
- Line 712 still orders the eBPF placeholder replaced. The plan marks that feature wontfix.
- Line 763 refuses to frame JavaScript frameworks as the alternative to Wham. Line 604 decides that demos run on Alpine.js.
- `docs/adr-ci-execution-manifest.md:131` says nothing is open follow-up. No gate runs `run-manifest`.
- `ctl/docs/technical/rustc-cache.md:102-103` says a job cannot plant an entry a host build reuses. The recipe in `AGENTS.md` makes that false.

The root `AGENTS.md` says every fact lives in a canonical document. That rule only works when the documents are true.

## What the code does prove

The review found real strengths. They should not be lost in the list above.

- Tenant isolation held on every Platform route traced. No cross-tenant read or write was found.
- The claim handshake binds before it verifies, in two requests.
- ES256 verification, session cookies, SQL parameter binding and OCI unpacking held.
- The plan store is sound: one write lock, a per-entity compare, sync before rename.
- All twenty remediation features from the 2 November review merged within a day.
- No Kubernetes, no axum, no Redis: the "keeps protocols, drops vendors" claim holds in Melt's dependencies.

In one sentence: the identity and Git core is proven, every execution and payment milestone rests on fixtures, and the plan must reopen with the untracked customer-path items before anyone can call a stage exited.
