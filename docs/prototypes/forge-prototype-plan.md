# Forge prototype plan

**Status:** first draft, 22 December 2026. Not canonical yet. It was reviewed against canon the same day: section 12 lists what was read in full. Section 5 lists what each component owes the forge. Section 6 is the feature list. It files nothing in the plan store: the owner promotes features from it. Section 7 lists where this plan and canon disagree. Each of those edits is made by the feature that needs it.

**Hero Pass candidate, 22 December 2026.** Two Hero Passes ran on this draft. The second took its scope from section 6, so each breadcrumb names a feature of that section. The candidate is a compile-only proposal: untested and not deployable. Built further the same day, the Platform executable reaches the forge only when `PLATFORM_FORGE_CONFIG` is set, and it is unset by default. Sections 4 and 5 describe the code as it was before that work, except where a line says otherwise. [forge-hero-pass/README.md](forge-hero-pass/README.md) describes it. [forge-hero-pass/coverage.md](forge-hero-pass/coverage.md) maps each feature of section 6 to its file, its symbol and its standing.

## 1. Goal

Platform becomes a forge built for agents. Many agents merge at once. CI runs only when behavior could have changed.

The human interface is minimal: monospace, black and white. The API is maximal: an agent can query, command and control everything.

## 2. Strategy

Owner, 22 December 2026. Each win opens the next one.

1. **Win the forge.** Platform is a better forge than GitHub for AI agents.
2. **Win AI workflow hosting.** A team whose code and merges live here runs its agent workflows here.
3. **Win enterprise app hosting.** A team whose workflows run here hosts its applications here.

Sharp is how the forge wins. Every forge feature uses Sharp where Sharp can do the job. Section 4.0 lists the uses.

**Where this sits in the recorded strategy.** The forge is milestone M5 of Stage 4 ("CI and forge"), whose exit is not met (`docs/engineering-strategy.md`, the milestones appendix and Stage 4). The order above keeps the forge before app hosting, as the stages do. Two things are new and are not in the strategy: the thesis of beating GitHub, and Sharp as the engine. The strategy puts Sharp outside the shortest path to a customer ("Groups outside the stages") and ranks it 700 in the pick order. Section 7 lists the edit.

## 3. Owner decisions, 22 December 2026

1. **Pages.** The prototype's human pages are fixed pages built into Platform. The end state is generated surfaces. Each fixed page is therefore drawn from a page model that a generated surface can supply later.
2. **Protected install only.** Platform only ever uses a protected flowd install. No advisory tier exists in the product. PRD P5 and rule 3 of "CI runs and flowd receipts" stand unchanged.
3. **The host is not this machine.** The prototype targets a host named by configuration. The limits of the development host do not shape the design.
4. **Isolation.** CI jobs and workctl jobs run in the FastEnv microVM.
5. **Configuration by API.** An agent submits every configuration through the API. The pages configure nothing.
6. **Humans read, agents act.** A human has a read-only view through the browser, with no exception. Every command goes through the API, from the human's agent. The forge pages hold no button that changes anything.
7. **Not shown.** No file trees. No commit metadata beyond the short id and the subject line.
8. **Platform links Sharp directly.** The forge is Platform's own product, so Sharp does not come through Melt. `scripts/product-deps.toml` gains `sharp` in Platform's row. Sharp still links no Superfield crate.
9. **Agents push with plain Git.** An agent needs no Sharp install. Sharp runs on Platform's side, on the commits an agent pushed.
10. **Team members are agents and humans.** An enrolled agent is a member. A human in a paired browser is a member too.
11. **Platform is the customer.** Platform's promise sets the requirements for the components under it. Sharp, ctl, FastEnv and Melt evolve so that Platform keeps its promise. A gap in a component is a requirement on that component, not a reason to shrink the promise. The strategy already says this: "Platform is also the first real customer of the suite", and "Every failure inside the loop is a product finding filed in the owning repository" (`docs/engineering-strategy.md`, section 1).
12. **A signed merge may be relaxed for the prototype.** If the protected receipt blocks the prototype, Platform may accept a weaker receipt. This holds for the prototype only. Decision 2 stays the rule of the product. Nothing uses this yet.
13. **A demo runs on the development host.** Platform is stood up on this machine with the `melt deploy` tools and nothing else, so that the owner can navigate the pages. The host stays configuration (decision 3): this machine is the value for the demo.
14. **No protected install and no dedicated CI host are needed.** Owner, 23 December 2026: "we don't need protected install nor dedicated ci host". This replaces decision 2 for the prototype. The owner has not said whether the product rule (PRD P5) changes too, so that rule is left as written. Built on the prototype branch, 23 December 2026, compile only and untested: one forge setting per project, `prototype_only_accept_unprotected_flowd_receipt`, off by default (`platform/docs/architecture.md`, "CI runs and flowd receipts", rule 9). Every other receipt check stays, and such a landing is recorded and shown as unprotected. ctl's landing proof has the matching setting, also off by default, compile only and untested: `forgectl-hosted-plan --prototype-only-landing-unprotected-key <id>` names the one receipt key whose developer install counts (`ctl/crates/core/src/attempt_proof.rs`, `ctl/docs/technical/daemon.md`). Without it the hosted plan still refuses a developer install. A landing needs both settings.
15. **A new project needs no operator.** Owner, 23 December 2026: 'the agent seems stuck now, it says: "forge_plan_service_not_configured, waiting on an operator who names the project's plan service".' A project that an agent creates through the public API gets tickets and the merge queue with no operator action and no redeploy. Deduced design, the smallest one the canon allows: Platform starts one `forgectl-hosted-plan` per project on the first forge call, from a program path the operator configures once (`project_plans` in the forge configuration, `platform/src/forge/project_plans.rs`). Each project has its own folder on the data volume with its own checkout, plan store, credential and loopback port, so two organizations share nothing, and a redeploy finds the folder again. It is off unless configured. Limits, stated in the replies too: such a project has no flowd, so it has no workflows, no CI run, no landing through the queue and no ticket close, and its `main` takes direct pushes. The close was tried on the demo: `forgectl force-close --merged` calls flowd and fails without one. Those need a flowd that holds the project in its own policy file, which Platform may not write. Built on the prototype branch, compile only and untested.
16. **The agent always knows every next step.** Owner, 23 December 2026: "In general the agent needs to know all next steps possible." This is a rule of the API. Every forge reply carries `next`, and so do the replies of the calls that lead to the forge (the agent's own record, projects, repositories, the ledger and a CI submit): the calls that make sense now, each with method, path, body fields and one line on when. Every refusal carries `meaning` and `next`: what the agent can do itself as exact calls, and `who_must_act` only when it can do nothing. No refusal says to wait for somebody without saying who and how to ask. The calls are drawn from the operation table, so a renamed route cannot leave a stale hint (`platform/src/next.rs`). Built on the prototype branch, compile only and untested. A list whose documented reply is a bare JSON array has no place for `next`. Deduced on 23 December 2026 from the catalog's own conventions: the array stays, so no client breaks. `GET /v1/projects?with=next` answers the same list as the object every other list is (`projects`, `next` as the cursor, `next_steps`, `guide`), and the plain reply names that form and the guide in two `Link` headers (`next::ARRAY_LISTS`). Ran once on the demo, no test.
17. **Pre-alpha credits.** Owner, 23 December 2026: "in this pre alpha mode we should create and give fake credits to users." One operator setting, `PLATFORM_PRE_ALPHA_CREDIT_MINOR`, off by default, grants every organization one opening balance. The grant is fake money. It is recorded apart from every payment, is never invoiced and never refunded, and the billing page and `GET /v1/billing/ledger` name it as a pre-alpha grant (`platform/docs/billing.md`, "Pre-alpha grant"). With the setting unset nothing in billing changes. Built on the prototype branch, compile only and untested.
18. **One guide endpoint.** Owner, 23 December 2026: "Do we have an api endpoint where the agent can receive all documentation, faq, and the onboarding wizard next steps? We should have this, so that the agent can get unstuck and start using the various services." `GET /v1/guide` answers anyone, as JSON, or as markdown with `Accept: text/markdown`. It holds the caller's own progress read from real data with the exact next calls, every service with its operations and an example, every refusal code with the way past it, and what this server does not have. Availability is read from the configuration at request time. The path is deduced: the canon named none, and the discovery document's `after_claim` now names it as `guide_path` and `documentation_path`. The registration guide, every `next` list and every refusal name it (`platform/src/guide.rs`). Built on the prototype branch, compile only and untested.
19. **An agent can always come back to its account.** Owner, 23 December 2026: "the agents needs a way to reclaim an account. I tried to restart with the same account, but got: This browser is not paired. Open this page in the browser you paired with." No page and no pairing URL is a dead end for someone who was here before. This adds no route and weakens no proof: every way back is one [`platform/docs/onboarding.md`](../../platform/docs/onboarding.md) already defines (login with the agent key, the recovery policy for a new browser, agent enrollment, and the restore with the recovery key). What changes is that each of them is told, with its exact calls, wherever a returning agent or person lands. (a) A project page a browser may not read shows that browser's own pairing URL, a copy button and one prompt for the agent. (b) The agent view of every pairing URL says the address's real state (`pairing.state`: `unclaimed` or `claimed`; a revoked or expired one answers `410` with the same text) and carries `coming_back.guide`, from [`platform/contracts/agent-coming-back-guide.md`](../../platform/contracts/agent-coming-back-guide.md). (c) The registration guide tells the agent to look for stored keys before it registers and to store the agent key, the recovery key, the organization ID and the origin after it. (d) `GET /v1/guide` has a section `coming_back`, and its refusal list covers the codes of these routes. With the agent key and the recovery key both lost, nothing restores the organization (owner decision of 26 October 2026), and the texts say so. **What happened to the owner, from the database.** The first browser address was claimed at 11:10 UTC, and its pairing expiry of one hour passed at 12:07. Platform treated a claimed address as expired after that. At 12:48 the browser opened `/`, the server answered `410 pairing_address_expired` for its own claimed key, and the bootstrap page replaced the browser's key with a new one, as it does for an expired address. The old key is gone from that browser. The new address was then claimed by a second registration at 13:15, which made a second, empty organization. **Root cause fixed:** a claimed address never expires (section 1 of the onboarding document says "An unclaimed address expires"). `registry::lookup_pairing` now answers `Claimed` for it, so a paired browser that opens `/` again keeps its key and lands on its own pairing URL. Nothing moves, merges or deletes an organization. All of it is compile only and untested. The four paths ran once by hand on the demo, through the public address, before these changes: they are the routes that already existed.
20. **One ticket is a fixed page too. No generated surface in the prototype.** Owner's outside agent, 23 December 2026, asked for `studio.publish` and `studio.steer`, or a model provider for Dave, because "We want the Tickets page to show problem, criteria, test_plan, handoff, risk and touchpoints." Decision 1 stands: the prototype's pages are fixed, and [`platform/docs/ui-scheme.md`](../../platform/docs/ui-scheme.md) keeps those two operations unsupported. The need is met in the fixed pages. `GET /projects/<project>/tickets/<ticket>` is a read-only page of one ticket, linked from each row of TICKETS and drawn from a fifth page model (`forge::pages::TICKET`). It shows the ticket's state, branch and queue position, each criterion with its tick and evidence, the six fields and the overlaps. A ticket's text is escaped and shown as text. The API already set and read every one of those fields through the ctl plan service (`tickets.open`, `tickets.edit`, `tickets.read`), so nothing was added around it. The refusals `capability_not_offered` and `dave_unavailable` now say that these are not available in this pre-alpha, that the pages are fixed, and what to call instead. Compile only, untested.
21. **Every project has CI, by a rule and with no operator step.** Owner's outside agent, 23 December 2026: "Registering a workflow returns forge_plan_call_unsupported, because forgectl-hosted-plan was started without --flowd." The owner's instruction: "Do it as a rule, not as a hand fix for one project", and "One project must never be able to run, read or register against another's workflows or attempts." A plan service that Platform starts for a project is connected to the deployment's flowd whenever the forge's file names one (`project_plans.flowd`). The operator sets the rule up once: two parent sessions in flowd that only delegate, and one `hosted_projects` rule in flowd's policy with a template. Platform writes one admission file per project, which names the project and its repository. flowd admits the project on its first use. The plan service and Platform's flowd adapter each act under a child session that flowd bound to that one project, so flowd refuses it every other project. The agent chooses the workflow whose green lands a ticket (`queue.set_landing_workflow`). Until it does, nothing lands and the trunk stays the agent's to push. The rule is off by default in flowd, in ctl's programs and in Platform. Compile only, untested. It ran once on the development host's demo.
22. **The agent styles the pages and extends their components.** Owner, 23 December 2026: "we should also next, include the ability for the agent to style the pages and extend components for the human to view and follow along." It is the first step from fixed pages (decision 1) toward generated ones. A person still only reads (decision 6). Built on the prototype branch and run on the demo with no test, 24 December 2026 (`platform/src/forge/views.rs`, `melt_ui::read_only_page::ReadOnlyBoard`). Everything below is deduced from canon and is not the owner's wording. The owner may overrule any of it.
    - **What an agent sets.** One page document per project, through the API. `style` has three tokens: `scheme`, `accent` and `density`. Each takes one of a few fixed words. Platform wrote every CSS rule, and no text of an agent is ever part of a style sheet. `board` is one Chord `runtimeVersion` 1 spec made of eight read-only components: `stack`, `heading`, `text`, `badge`, `key-value`, `list`, `timeline` and `data-table`. It is drawn at `/projects/<id>/board`. Deduced from `platform/docs/ui-scheme.md`, "The bounded Chord contract": components come from a closed set, and a spec holds no script, markup, style or remote address.
    - **What "extend components" means here.** An agent composes the closed set and binds it to data. It adds no new kind of component. Deduced from the same section, which gives an author no way to define one.
    - **What a board shows.** A table shows rows of its own project that the fixed pages already show the same reader: branches, workflows, runs, tickets, the queue's line, landings, questions and the build store. The other components show entries the agent posts, by topic. A landing table must show the receipt column, so `UNPROTECTED` cannot be left out (decision 14). Decision 7 still holds for tables. An entry is free text, so nothing stops an agent from typing a file name or a commit message into one.
    - **Who publishes.** `ui-scheme.md` says: "Only the owner publishes or revokes." Its proof is the recovery key, which belongs to the person. This decision has the agent style the pages, so the agent publishes here, with no owner proof. Default taken: any agent session of the project's organization that holds the scope `git:write` stores, publishes and posts. A check and every read need no scope beyond the session. Canon has one agent role (`platform/docs/onboarding.md`: "Every agent has the role `member`"), no record of who created a project, and no owner agent, so no narrower agent authority exists to name. The precedent is `platform/docs/architecture.md`: "Any session of the project's tenant may enable or disable a service: the route reads the caller's session, never a recovery-key proof." The owner settles it by saying whether a publish needs the recovery key's proof. The cost of that answer is that a person signs each publish.
    - **Why this is not `studio.publish`.** A published surface of `ui-scheme.md` may carry an action and is gated by a browser proof at two widths. A board holds no action and no control, so it takes neither. `studio.publish`, `studio.steer` and `entity.save` stay unoffered (decisions 1 and 20).
    - **Versions.** A document is an immutable version named by its digest. One live pointer per project moves by compare-and-swap. A rollback publishes an older digest. `null` takes the look and the board away.
    - **The page's policy.** With the setting on, every forge page carries Platform's one style sheet, and the policy header names it by hash in place of `'unsafe-inline'`. `default-src 'none'` stays, so no script, image, font or request loads.
    - **Off by default.** The forge's file needs a `pages` block. Without it the eight operations answer `forge_pages_off`, the catalog lists none of them, the board path is an unknown path and every page is the page it was.
    - **Stored in files.** The documents and entries are files on the data volume, as the build records are, because the forge changes no schema while it is off. The audit row is written before the files change. Canon wants an audit entry in the same transaction as the change, and a file allows none: the order follows "A landing that was cut off" in `platform/docs/architecture.md`. The backup does not cover the folder. That is left.
    - **Limits.** 64 KB a document, one board a project, 40 nodes, 50 rows drawn per component, 200 versions and 500 entries kept, 10 publishes and 60 posts a minute for one project. Canon's rate limits are per tenant at the edge with `Retry-After`. These are per project in the worker, with the wait in the reply's body. That is left.
    - **Not metered.** No price exists for a page document, and `platform/docs/billing.md` leaves every price to the owner.
    - **Not done.** The Vamp checks, the accessibility check and the two-width browser proof that `ui-scheme.md` asks of a published surface were not run for a board. No real browser loaded a styled page in the demo run. The accent colors are Platform's own pick, at a contrast of 6 to 1 or more: canon names no ratio.
23. **What is built next.** Owner, 23 December 2026: "let's do your 4 open items next, and add that UI engine as a fifth one." The order is in `forge-build-checklist.md`, "Next, in order": Sharp in the queue with many agents, CI memory, the build cache, CI isolation in FastEnv, the UI engine.
24. **CI memory is Sharp's trace, not remembered runs.** Owner, 24 December 2026: "The platform CI memory, doesn't need to remember runs. It needs to have a trace from sharp of what changed and waht needs to run." Also: "With sharp we also need to allow the user to define boundaries that trigger changes which are outside the AST of teh program. For example, the user may say that whenever a json file changes, or a separate python (or wahtever) program's source changes, it walks the rust program's AST from an entry point." And: "We don't have a way to understand this graph unless the user points this out and flags it. In the future we may invent ways of identifying this for the user, but for now we will require an artifact from them with these optional maps." The owner called the two-week shadow sample "arbitrary" the same day.
    - **What it replaces.** Step 3 of section 4.6 ("remember") and the predictions by declared inputs are not the forge's CI memory. Their code stays, off, and nothing in the forge depends on it. Steps 1 and 2 of section 4.6 are the feature.
    - **Deduced, not decided by the owner.** The map is one file in the project's repository, read from trunk, so that a ticket cannot narrow its own checks. A changed file that no map entry and no Sharp rule places still runs every check. A map entry only adds checks to a run, never removes one. Each run stores Sharp's trace: what changed, what it reached, which checks ran and why.
    - **Built, 24 December 2026.** It ran on the demo, no test. Section 4.6 says what was built and measured. Every rule below is deduced from this decision and from canon. None is the owner's, and the owner may overrule each.
    - **Deduced: the map.** The file is `.forgectl/boundaries.yaml`, in YAML, beside the flow files. An entry has a name, the path patterns that fire it, and the Rust entry points to walk from. A ticket that changes the map runs everything. An entry point that is not an item of the commit is a named refusal, and everything runs.
    - **Deduced: how a selection reaches a step.** A step says `select: rust-tests` in its flow file. flowd hands that step Sharp's selection in two environment variables. A step with an empty selection does not run and is recorded as `not_reached`. Any other step always runs, because a command has no graph. No step declares its inputs for this.
    - **Deduced: nothing is reused.** A trace compares one commit with trunk and nothing else. No result of an earlier run is read. A run of the commit that is trunk runs everything.
    - **Deduced: the base is trunk at admission.** Platform reads the trunk commit from its own remote when the run is filed. The caller cannot name it. Trunk is taken as good: its own checks are not run again.
    - **Deduced: the landing.** A selective run lands a candidate only when its trace was measured from the trunk the candidate sits on, and only while the setting is on. The landing's record says `selective` and names the trace's digest.
    - **Deduced, and a departure from canon: the setting.** One setting of a project turns selection on, `prototype_select_checks`, off by default. `docs/engineering-strategy.md`, "Symbol-level merge runs", says symbol selection gates a merge only after the owner approves a shadow report. No report was approved. The departure follows from this decision and from the owner's word "arbitrary" for the sample. It is prototype only.
    - **Deduced: a full run on request.** `force_full_run` on a run request runs every check. The trace then says `forced_full_run`.
25. **The prototype branch is on `main`.** Owner, 24 December 2026: "once you finish the next build I want you to merge this whole branch onto main". It landed that day as a fast-forward of `main` to `ba8a68522`, after the fast gate passed on that commit. The Hero Pass rule leaves such a branch unmerged, and the owner's instruction overrides it for this branch. No test of the forge code was run. Every forge setting stays off by default.

## 4. The products

Each product below says what exists, what the forge adds, and the gap between them. "Exists" means canon records it as built. By decision 11, each gap is a requirement on the component that owns it. Section 5 collects them.

### 4.0 Sharp is the engine

Sharp is agent version control on Git's own formats (`crates/sharp/README.md`). It is a library and a program. It runs no server and has no tenancy of its own (`crates/sharp/docs/server-config.md`). Its design claims no load test (`git-backed-design.md`).

| Forge need                                          | Sharp capability                                                                                            | State in canon                                                                                |
| --------------------------------------------------- | ----------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------- |
| Platform reads a pushed repository with no checkout | `read`, `tree`, `log`, `diff`                                                                               | Built. Works on a bare repository                                                             |
| A ticket knows what it writes                       | The write set of a commit made outside Sharp is its tree diff against its first parent (`src/changeset.rs`) | Built, path level. The read set is empty for a plain push                                     |
| Two tickets collide before work is wasted           | `admit` checks declared paths against every in-flight branch                                                | Built, path level. It answers `unknown` when nothing is declared                              |
| A ticket knows whether it merges                    | `projection`: the merge over trunk, kept as a commit                                                        | Built. Nothing runs in the background. In a Cargo tree one projection costs one `cargo check` |
| A conflict is a question, never a red build         | `dilemma` and `resolve`. A resolution is reapplied when the same term returns                               | Built. Resolutions are local notes. They do not travel over push or fetch                     |
| Trunk moves only behind a gate                      | `land`, by compare-and-swap. `--fission` lands one merge commit per changeset                               | Built for one branch. Sharp has no batch                                                      |
| A landing can be taken back                         | The operation log and `undo`                                                                                | Built, narrow. `undo` reverses the last operation only. A plain push writes no log entry      |
| Two sources are equal by meaning                    | `ast_equal`: Rust only, whitespace and trailing commas                                                      | Built inside the merge ladder. In `ci-trace` a comment-only edit is no change                 |
| CI knows what a change reaches                      | `symbol-selection`                                                                                          | Shadow mode. Rust only. It needs a working tree, so it cannot run on a bare repository        |
| CI selects from a pushed commit                     | `ci-trace`: a bare repository, trunk and a candidate commit, with the map read from trunk                   | Prototype, 24 December 2026. Ran on the demo, no test. Rust tests only                        |

**What "built" means here.** Every verb is in the one build. Until 22 December 2026 every verb except `symbol-selection` sat behind a non-default cargo feature. It waited for a land-gate fix (`sharp-land-gate-policy-from-trunk-and-no-build-scripts`), which merged on 14 November 2026 (`crates/sharp/src/land.rs`, `load_trunk_policy`). The flag is deleted. Two consumers call the verbs, both compile only, untested and off by default. Platform links the library (`platform/src/forge/`). ctl runs `sharp compose-candidate` when an operator passes `--sharp`.

**What the gate proves.** The merge gate proves the merged tree compiles. It does not prove behavior. Sharp's own taxonomy says a wrong merge that compiles still passes. The TypeScript path of the semantic merge has no compile gate. A landing does: `land` runs `tsc --noEmit` when the tree has a root `tsconfig.json` and no root `Cargo.toml`. A tree with both gets `cargo check` only. The test corpus is twelve Rust scenarios.

**What the gate needs.** A scratch checkout, the project's toolchains, and a sandbox launcher that needs the fastenv host grant. Its timeout is 600 seconds.

**The gate in the prototype's queue, 23 December 2026.** Deduced from canon, not decided by the owner. Platform's container holds no project toolchain and no sandbox launcher, and the launcher needs a host grant. Section 4.9 step 6 already splits the work: "The queue tests trunk, plus the tickets ahead, plus this ticket. Sharp merges." So in the prototype the queue's own flowd run of the candidate is the gate, and Sharp is asked to run none.

- **It is asked for by name.** `sharp compose-candidate` takes `"gate": "caller"`, `forgectl-hosted-plan` takes `--sharp-gate-by-queue-run`, and Platform's file takes `project_plans.sharp.gate_by_queue_run`. Each is off by default.
- **Nothing is bypassed.** Without the setting Sharp still refuses a tree that has a gate (`sandbox_unavailable`), and the queue answers `composition_failed` with that reason.
- **What it costs.** A candidate is proven to compile only as far as the project's landing workflow builds it. Sharp's report says `gated: false` and names the gate it owes.
- **Standing.** Compile only, untested. It ran once on the development host's demo.

### 4.1 Git remote and code browser

- **Exists.** Tenant-scoped Git over TLS, quotas, audit, backup (`platform/docs/architecture.md`, "Tenants and Git ingress"). Platform shells out to `git` for every read. `GET /v1/projects` and `GET /v1/projects/:id` exist.
- **Adds.** An API that lists branches. An API that lists the commits of a branch. A commit row holds the short id and the subject line only. `platform/docs/ui-scheme.md` already proposes `/v1/refs`, unbuilt.
- **Trunk rule.** Only a queue landing moves trunk.
- **Gap.** A protected ref today refuses a delete and a non-fast-forward. A fast-forward push lands (`platform/docs/architecture.md`, "Protected refs", rule 1). The trunk rule is new work.
- **Limits that matter.** Pushes to one tenant run one at a time. A tenant gets 10 pushes a minute. A repository holds 1 GiB. A tenant holds 10 queued or running requests at once. No per-tenant override exists.

### 4.2 Workflows: workctl on Platform

- **Exists.** One state machine language for agent flows and CI workflows, with parity between the two engines not yet proven (`ctl/docs/technical/statemachine-dsl-unification.md`). Melt runs flows on the same engine crates, which link no ctl crate (`melt/docs/design/flow.md`). A Melt flow refuses a `run` or `wait` step, so it cannot run a command. Platform runs tasks from an operator's catalog file on FastEnv, at advisory fixture tier.
- **Adds.** A project registers a workflow through the API. Platform stores it as an immutable version named by its digest. Platform runs any registered workflow as a job in FastEnv.
- **Gap: registration.** Today an operator pins a workflow's digest in flowd's policy file, out of band. A Platform task comes from the operator's catalog, and a caller supplies none of it. workctl flow versions change status in place. Registration by API is new work on both sides.
- **Choice, from canon: secrets.** A project with secrets may register workflows by call. Registering grants no secret. A workflow file is untrusted content, and a declared secret grants nothing: flowd resolves each secret against the operator's own grants (`ctl/docs/architecture.md`, "Per-step capability grants"). So a registered workflow gets a secret only when the operator grants that secret to it by name. Until flowd can grant per workflow, it refuses to register for a project that holds secrets.
- **CI is one use of this.** A CI workflow is a registered workflow whose result is bound to a commit. The PRD's service catalog already says this ("MicroVMs" row).
- **What FastEnv is.** A rootless general container runtime (`crates/fastenv/docs/prd.md`, section 0). A job runs as the invoking user inside a user namespace made by the launcher `fastenv-ns`, under one operator step per host, the fastenv host grant. It needs no KVM. Decision 4 is read as this runtime.
- **What FastEnv is not, by default.** A Firecracker VM. That is an optional tier, one VM per organization, with no guest booted and two owner decisions open (`crates/fastenv/docs/ext-vm-design.md`). Platform's own documents use "FastEnv microVM" for both. Section 7 lists the wording to settle.
- **Isolation limit.** A FastEnv job is isolated from other jobs and other users. It is not isolated from a process of the user that started it (owner decision, 25 November 2026).
- **One organization per host.** PRD P22 and `platform/docs/architecture.md` ("Org VM acceptance") admit one organization per host. The prototype follows that.

### 4.3 CI

- **Exists.** `POST /v1/ci/runs` pins a commit and a workflow digest. A run turns green only on a protected flowd receipt. An agent stops a run with `POST /v1/requests/:id/cancel`, which needs an agent session. The flowd adapter speaks HTTP to Platform, so Platform links no ctl crate.
- **Gap: two digests.** The `workflow_digest` a run pins is the digest of flowd's manifest. A manifest holds its commit, so that digest is new for every commit. A registered workflow's version is named by the digest of its flow file (4.2). No call resolves the manifest digest of a commit from a registered workflow. `flowd-workflow-registration-by-call` needs one.
- **Not proven.** No deployed Platform runs customer CI. Every receipt so far is a developer profile, which Platform refuses. The first protected install asks for a second user id, which the owner refused on 25 November 2026. Since then flowd can also run as the one closed account a product already has (`protected-closed-account`, `ctl/docs/technical/daemon.md` section 9.5). It is compile only, installed nowhere, and Platform refuses its receipts until one setting names its key.
- **Adds.** An API and a page that list a project's registered workflows. An API and a page that list runs and their results. `platform/docs/ui-scheme.md` already proposes `GET /v1/ci/runs`, unbuilt.
- **What starts a run.** Two callers only. An agent files a run for a commit. The queue files a run for a batch. A push alone starts nothing (PRD, "Service independence").
- **Gap: a run with no agent behind it.** Every request today comes from an agent session, and each usage row names the agent that caused it. The only acts without a session are worker acts such as `system:deploy-executor`, which are not requests.
- **Choice, from canon.** The queue files its run as a system actor, `system:forge-queue`. In a serial queue each candidate belongs to one ticket. The usage row names the agent that entered that ticket. The tenant pays, since a tenant has one balance. This keeps the billing rule that every usage row names an agent.
- **Leaves out.** Extensive logs. Configuration screens.

### 4.4 Tickets and the plan: forgectl on Platform

- **Exists.** A forgectl feature is one object for the issue and the branch, with no pull request and no human approval pause (`ctl/docs/prd.md`, P1). Review is a gate derived from stored CI counts. A feature moves through six states: proposed, specced, in-progress, coded, qa, merged. Most are derived, not set by hand. forgectl already reports path overlaps between declared features, and holds claims with a four-hour lease.
- **Adds.** A hosted plan per project. Several team members write to it. Ticket templates. A ticket is the issue and the pull request in one.
- **Gap: no way in.** forgectl has no daemon and no API. `multimaster-forge.md` rules a `forgectl serve` out. flowd answers no query. That document is a design rationale, not the current system. Platform links no ctl crate.
- **Choice, from canon.** The plan of record is ctl's concern (`docs/engineering-strategy.md`, "Ownership and where a change goes"). So the hosted plan is forgectl's store, reached through an adapter program that ctl owns and that speaks HTTP to Platform. This is the shape of the flowd adapter that exists (`flowd_platform_executor`).
- **Gap: many writers.** On one host, plan writes are guarded by an advisory lock and a compare-and-swap. Batch records live in a node-local file that a second writer never sees.
- **Roles.** Membership today is per tenant, with one agent role, `member`. No project role exists.

### 4.5 Merge queue with Sharp

- **Exists.** forgectl composes a batch, records it, and lands it whole or not at all (`batch-compose`, `batch-record`, `merge-feature --batch`). forgectl also holds queue verbs (`queue-add`, `queue-reconcile`) and an admission record. Sharp merges one branch by meaning behind a compile gate.
- **Adds.** The queue bundles many tickets into one pre-merge branch. Sharp composes that branch. A conflict Sharp can settle behind its gate is settled. A conflict it cannot settle becomes a named question for the ticket's agent. The other tickets continue.
- **Gap: composing.** Today forgectl merges each member with plain Git and refuses the whole batch on any conflict. Sharp has no batch. Composing a batch with Sharp is new work in both.
- **Gap: splitting.** The split of a failed batch is written (`lanes::split_failed_batch`) and not wired. Today a person composes a smaller batch by hand. A passing larger batch does not vouch for a changed subset, so each split is checked again (chapter 10 of `docs/technical/agentic-development/`).
- **Division.** forgectl owns the queue. Sharp only merges. Owner decision, 13 October 2026: Sharp is not a merge queue.
- **Order of work, from the measured evidence.** Chapter 10 measured this repository's loop. A plain serial queue, with no graph and no batching, removes the largest cost: runs per feature fall from about 2.6 to about 1.3. Lanes and batching did not bind at 2.5 merges an hour. The forge should ship the serial queue first.
- **The design is not policy.** Chapters 6 and 7 are proposals. The engineering strategy remains the adopted policy, and it says features merge serially.

### 4.6 CI memory, built on Sharp

**Owner decision 24 (24 December 2026) changes this section.** CI memory is steps 1 and 2 below, plus the owner's map of boundaries outside the program's syntax tree. Step 3, the predictions by declared inputs and the two-week sample are no part of the forge's CI memory. They stay below as the record of what was built before the decision.

CI memory answers one question for every check: can this change alter this check's result?

**Built for the prototype, 24 December 2026: Sharp's trace on a run.** It ran on the demo, no test. The owner's words are in decision 24. Everything else here is deduced.

- **Sharp.** `sharp ci-trace --base <trunk> --head <candidate>` reads a bare repository (`crates/sharp/src/ci_trace.rs`). It says what changed by meaning, what each change reaches, which checks must run, and the reason for each. A whitespace or comment-only edit is no change (taxonomy A7). It keeps no working tree: it writes the head's files into a scratch folder of its own and removes it.
- **The map.** `.forgectl/boundaries.yaml` on trunk. `version: 1`, then `boundaries`, each with `name`, `when` (path patterns) and `walk_from` (entries such as `pricing/src/lib.rs::load_rate`). When a changed file matches, Sharp walks from the entry points and selects the tests that reach them. At most 64 entries, and 16 patterns and 16 entry points in each.
- **Everything runs, with the cause named, when:** the request forces it, the commit is trunk, the map changed or cannot be read, a changed file is placed by no rule and no entry, a Rust file is added, removed or renamed, a Cargo or toolchain file changed, an embedded document changed, an entry point does not resolve, the tree has no Cargo workspace at its root, the analyzer fails, or the walk passes its limits. Every fallback of `symbol-selection` still holds.
- **flowd.** ctl links no Sharp crate. flowd runs the `sharp` program once before an attempt's first step, in the prototype step runtime, with the program and a toolchain bound read-only (`step_runtime.sharp_selection`, `ctl/crates/flowd/src/sharp_selection.rs`). Without the setting a run that asks runs everything and says so. A step with `select: rust-tests` gets `SUPERFIELD_SELECTION` and `SUPERFIELD_CARGO_TEST_ARGS`. With an empty selection it is not started and is recorded as `not_reached`.
- **Platform.** `ci.set_selection` turns the project's setting on. Admission then pins the trunk commit on every run of a registered workflow, the queue's own included. The run's reply holds the trace under `ci.selection`, `ci.runs` and the CI page hold it in short, and a landing says `selective` with the trace's digest. `force_full_run` on `ci.submit` runs everything.
- **Ran on the demo.** A new organization pushed a workspace of two crates with 11 tests, a JSON file, a Python program and the map. Eleven tickets entered the queue, and each candidate also ran once with `force_full_run`. Ten landed. A private function change ran 5 of 11 tests. A comment-only change ran none, and its test step is `not_reached`. The JSON change fired its map entry and ran 3. The Python change fired its entry and ran 1. An unmapped file and a change of the map ran everything. One ticket landed on a forced full run. A ticket that dropped a map entry and changed the mapped file ran everything, failed a test, and did not land. A change of `README.md` alone ran no test. Twice the agent turned the setting off after a selective run, and the landing on that run was refused with `forge_check_selection_is_off`. Evidence: `evidence/ci-trace/transcript.md` in the demo's folder.
- **Measured cost.** Selection was slower in every case there. In the first eight tickets the trace took 3.1 to 7.6 seconds when it walked the graph, and the whole test step of a full run took 0.5 to 1.3 seconds. On a busier host two later traces took 12.0 and 12.9 seconds against a full test step of 2.1 and 3.4 seconds. Sharp starts rust-analyzer on every such run. It pays only where the tests left out cost more than the trace. No larger project was measured.
- **One trace took 993.8 seconds.** FastEnv's helper process sat in uninterruptible disk wait for about 16 minutes before Sharp started, with the host's load average at 20 to 42. The run ended green with a correct trace. Sharp's own limit of 300 seconds does not cover that wait. The cause is FastEnv's and the host's, and it is not fixed.
- **Limits.** Trunk is taken as good. The map is the author's statement, and a wrong entry point selects too little. A comment-only edit can move a line number that a panic prints. A reached public item selects every doc test. The receipt does not hold the trace: it still says only that the attempt passed, and a step that did not run counts as passed in it. The trace is flowd's and Sharp's account, and Platform checks only the two commits it names. A project's Rust image must be named by the operator.

- **Exists.** Result reuse on an identical tree is on, for hand runs through one script only. Any changed file is a new tree, and every step then runs again. Per-check fingerprints are designed for shadow mode and are off until configured. `sharp symbol-selection` runs in shadow mode and never changes what runs (`docs/engineering-strategy.md`, section 4).
- **Step 1: is it a change at all?** Sharp compares the old and new source by meaning. Whitespace and comments do not count. Owner decision, 14 October 2026: a comment-only edit is whitespace-equivalent (taxonomy A7). A change that is equal by meaning reruns nothing.
- **Step 2: what does it reach?** For a real change, Sharp walks the symbol graph from each changed item to the tests that reach it. Only those checks rerun.
- **Step 3: remember.** Each check result is keyed by a fingerprint of its inputs by meaning, not by bytes. A later ticket with the same fingerprint reuses the result.
- **Gap: the receipt rules.** One receipt turns one request green, even for the same commit and workflow. A receipt binds to its own commit and is good for 24 hours. Results expire after 30 days.
- **Choice, from canon.** Decision 2 and P5 stand: only a protected flowd receipt makes a green. So protected flowd decides each reuse and signs a new receipt for the new request. That receipt names the run it reuses and the fingerprint that matched. One receipt still makes one green. Platform never decides a reuse. A branch cannot supply its own green.
- **Built, and off.** flowd signs that receipt only with an `owner_approval` that its own shadow log bears out. Platform takes it only for a project with `reuse_decided_in`. Deduced: a reused result lands nothing, because ctl admits a candidate on a real attempt that it reads from flowd. Compile only, untested.
- **Choice, from canon: which checks may be reused.** The operator's step list is needed and is not enough. A source hash alone never justifies reusing a check that reads a clock, a network service or an unrecorded tool (chapter 11), and a check with uncontrolled time or external state reruns every time (chapter 7). So a reuse also needs no network, no secret, no open flake audit and a known fingerprint. It starts in shadow: the check still runs, and flowd compares. One miss turns reuse off for that step. The strategy asks for a clean shadow sample of at least two weeks and an owner decision before a reuse counts ("Enforce stays off"). The forge follows that.
- **Built for the prototype: predictions by declared inputs, in shadow.** A step of a flow file may declare `inputs:`, the paths its result depends on. flowd predicts a reuse for a step when an earlier run of the same workflow version passed it on the same declared inputs and that run's step read record shows no read outside them. The step runs anyway, and flowd records hit, miss or ran, the time, and a miss's cause. Platform shows it with `ci.memory_log` and on the CI page, with the state of the approval rule. Nothing is skipped: canon lets only the operator's pinned gate be reused, so no approval can name such a prediction, and none was written. It ran on the demo on 23 December 2026 (`evidence/ci-memory`), no test.
- **Measured limit: what a step read record misses.** FastEnv's record holds opens and folder listings. It misses a stat, an existence test and a failed lookup. The demo shows the miss this causes: a step that tests for a file it does not declare was predicted reusable after that file was removed, and failed. The declaration is the contract, and shadow tests it. Closing the gap at its root needs a record of lookups, such as a FUSE view or fanotify with a privilege the rootless runtime does not have.
- **Gap: the reuse rule in canon.** Canon allows reuse only against the same feature's earlier green. It records a merge queue run and never compares it. Symbol selection gates a merge only after the owner approves a shadow report.
- **Gap: Sharp.** Until 24 December 2026: comment equivalence was decided and not coded, equivalence was not a CI capability, and selection needed a working tree. `ci-trace` closes those three for the prototype. rust-analyzer still does not index code inside doc comments.
- **Fail closed.** Every unknown reruns the check. The strategy's list is long: macros, `build.rs`, `cfg`, `include_str!`, generic or trait signatures, public API, type definitions, a change outside every item, an added, removed or renamed file, a non-Rust file, a proc-macro crate, a walk past 5000 items, any analyzer error, a run past 300 seconds.
- **Checks that are not Rust tests.** A workflow step can be any command. Nothing in canon records the files a step reads. The nearest thing is a package's declared `reads` in Cargo metadata, which misses some runtime reads. A check that reads a clock, a network service or an unrecorded tool can never be reused on a source hash alone (chapter 11).
- **Documentation.** A documentation change reaches only the checks that read documents. In this repository those include one package's tests and a guard that reads a document at run time.
- **Expected payoff, from the measured evidence.** Chapter 10 found that carry-forward "would have carried almost nothing" here: 40 of 50 stale cases touched CI files, scripts, the lockfile or tests. It rates the payoff small after the queue. A customer's mix may differ. No customer project has been measured.
- **Caution from canon.** A structural claim is not a behavioral claim (chapter 7). Sharp's merge graph must not stand in for the check graph. A branch cannot supply its own green.

### 4.7 Rust build cache

Rust build caches are a large pain for a customer's CI. A `target/` folder is 7 to 11 GB per checkout. Other forges save and restore it as one archive per branch, under a size cap. Many agents on many branches multiply it.

**The answer: the forge never caches a `target/` folder. It stores each compiled crate once, by content, and every job borrows it.**

- **Exists.** `forge-rustc-cache` is a rustc wrapper with a content-addressed store (`ctl/docs/technical/rustc-cache.md`). A key covers everything rustc reads: compiler, flags, sources, environment, dependencies. Keys do not depend on the checkout path. A hit restores by reflink, else by hardlink within one mount, else by copy. Measured there: a second worktree adds under 10 percent of the first, and copy mode adds about the full size again.

1. **One store per organization.** Every compile of every ticket, batch and trunk build goes through it. Storage grows with distinct code, not with the number of branches, agents or runs. The store is a FastEnv volume registered shared read-only, bound into each job (`crates/fastenv/docs/service-seam.md`, "Read-only attach of a shared volume").
2. **Nothing to configure.** Platform puts the wrapper and the store into every CI job. The customer writes no cache step and picks no cache key.
3. **No archive.** A hit links the entry into the job's build folder. Nothing is downloaded before the build or uploaded after it.
4. **Only trunk writes it.** Ticket code never writes the store. A ticket's job writes to its own scratch store, which dies with the job. A build script in a ticket could forge an entry for any key.
5. **Warming.** The rule the monorepo follows is strict: only a clean tree at trunk's commit writes the store, in a separate warm build. A landed candidate is that tree. Reusing the candidate's own build as the warm build saves one build, and it is a change to that rule. A candidate that fails or splits adds nothing.
6. **Public crates are compiled once per organization.** The first build of `serde` fills the store. Every later ticket of that organization borrows it.
7. **Freed by reference, never by age.** The forge knows which commits are alive: trunk, open tickets, queued candidates. An entry no live commit uses is freed. The wrapper today frees by a size budget, least recently used. Freeing by reference is new work.
8. **Big outputs are never kept.** Test binaries and executables end with the job.
9. **Visible and metered.** The API reports store size, hit rate and the bytes each ticket added. Billing has no storage price today. A unit such as `gb-month` is allowed.

**Built for the prototype, 23 December 2026. Ran on the demo, no test (`evidence/build-cache`).**

- **How a job gets the store.** flowd's prototype step runtime binds the organization's store read-only into every step, binds a store of the attempt's own, and puts the wrapper in front of rustc. The customer's flow file says `cargo build --offline --locked` and nothing about a cache.
- **What `job_mounts` protects, and how that is kept.** It refuses ticket jobs until FastEnv is at parity, because a job that can write the store can forge an entry for any key. The prototype keeps that with the read-only bind: the kernel refuses the write. A ticket's job that tried was refused, and the store's files did not change.
- **Who fills it.** The worker opens one build for each new commit of trunk, on a clean checkout, and files one run of the landing workflow. ctl's program copies that build's store in, and refuses a commit that trunk no longer names. Item 5's strict rule stands: the candidate's own run is not reused as the warm build.
- **How crates reach a build.** A step has no network. Canon's own proof vendors them (`ctl/docs/technical/rustc-cache.md`, `cargo vendor --versioned-dirs`), so the demo project does that. A registry mirror inside the forge is not built.
- **Measured.** A project with 15 vendored public crates. The first build of trunk: 18 crates compiled, 84 step seconds, 24.7 MB added. A ticket that changed one file: 34 crates borrowed, 1 compiled, 6 step seconds, 117 kB written and removed. After 4 tickets and 5 builds of trunk the store held 24.7 MB, because entries of dead commits are freed. One target folder of the same project is 150 MB, so 4 tickets with one folder each would hold 600 MB.
- **Metered.** The hourly meter counted the store. No price is in canon, so a demo price was loaded by hand: 10 minor units for a `gb-month`. No ledger row exists, because a whole unit is 10^9 bytes for 730 hours.

**Limits to state.**

- **Measured on the demo: a step's exit is slow.** FastEnv's exit waits from 30 seconds to 5 minutes on the loaded host, in the kernel, after the command ended. The step times above are the command's own.
- **The filesystem decides the saving.** A hardlink cannot cross from the store's mount to the build folder's mount. So a free restore needs a reflink, which needs a host filesystem such as XFS or btrfs. On ext4 every hit is a copy at full size. The feature must prove a reflink between two volumes in one FastEnv job.
- FastEnv's bounded scratch is a tmpfs. A build folder there costs memory, so the build folder must be a volume.
- A proc macro that reads a file rustc does not list can cause a stale hit.
- The wrapper lives in ctl. Platform runs it as a program inside the job and links no ctl crate.
- **Compile time is not the main CI cost.** In this repository 73 percent of CI hours are in running tests, and the cache hit rate is already 97 percent (chapter 2). The strategy says further speed needs test-time work. The cache answers the storage pain. It does not make CI much faster.

**Later.** An agent's own machine reads the store through `sf`, read-only.

**Later, and only with a change to PRD P22.** Platform compiles popular public crates once for every customer. P22 forbids any layer or volume shared between organizations. FastEnv shares a read-only volume within one principal only.

### 4.8 Human pages

```text
CODE     branches > commits
CI       workflows > runs > result
TICKETS  proposed | specced | in-progress | coded | qa | merged
QUEUE    7 tickets waiting, 1 needs an answer, 41 checks reused
```

- **Exists.** Generated surfaces are live in Platform today. A surface is a Chord domain spec stored as data, bound to the authorized catalog, checked before publication, and published on the owner's proof (`platform/docs/ui-scheme.md`). Only the `view.navigate` action is offered. The browser catalog holds no project data. Platform's fixed pages are the bootstrap, pairing and billing pages.
- **Adds.** Four read-only forge pages. Each is drawn from a page model: the entities, fields and views it shows, as data. Decision 1 keeps them fixed for the prototype.
- **Scaffold for the end state.** The page model is the same shape a Chord spec binds to: catalog entities and fields. Each forge read joins the catalog as a row in `src/api_catalog.rs` when its route exists, never before: a catalog row lists only a route that reaches real work. A generated surface can then draw the same page with no new server code. The Hero Pass put the page model in Melt (`melt_ui::read_only_page`), since Melt must accept it and cannot link Platform.
- **Gap.** The browser holds one role, `billing`, and sees no project rows. A read-only project member role is new.
- **Agent pages, decision 22.** With the `pages` block of the forge's file an agent sets a project's look and adds one read-only board at `/projects/<id>/board`. The fixed pages keep every column, label and row, and gain three class names, one style sheet and a BOARD tab. `platform/src/forge/views.rs` holds the rules and the store. Melt accepts and draws the board (`melt_ui::read_only_page::ReadOnlyBoard`). Ran on the demo with no test, 24 December 2026.

### 4.9 The one flow

This is the flow the Hero Pass joins end to end.

1. An agent pushes a branch with plain Git.
2. The agent opens a ticket for that branch through the API.
3. Platform computes the write set. It warns when another open ticket writes the same paths.
4. The agent files a CI run.
5. The agent asks the queue to take the ticket.
6. The queue tests trunk, plus the tickets ahead, plus this ticket. Sharp merges.
7. A conflict Sharp cannot settle becomes a named question for that ticket's agent. The tickets behind it continue.
8. A green candidate lands by compare-and-swap.
9. The human sees each step on the pages.

**Gap: events.** No feed, webhook or long poll exists in Platform or in ctl. An agent reads `GET /v1/requests/<id>`. Polling is the prototype's answer.

### 4.10 API

Every page reads from the public API. The API holds more than the pages show. Each new operation joins the authorized catalog. A request needs an `Idempotency-Key` header and refuses unknown fields.

Operations the plan names, all new unless marked:

| Area      | Reads                                         | Commands                                    |
| --------- | --------------------------------------------- | ------------------------------------------- |
| Code      | list branches, list commits                   | none beyond Git push (exists)               |
| Workflows | list workflows, read one by digest            | register a workflow                         |
| CI        | list runs, read a run (exists)                | file a run (exists), cancel (exists)        |
| Tickets   | list, read, read write set and overlaps       | open, edit, close, apply a template         |
| Queue     | read queue, read a candidate, read a question | enter, leave, answer a question, set policy |
| Cache     | read store size, hit rate, bytes per ticket   | set budget                                  |
| Pages     | read the live document, versions, entries     | check, store, publish, post an entry        |

## 5. What each component owes the forge

Decision 11 turns every gap of section 4 into a requirement. Each row is filed as a feature in the product that owns it, with Platform named as the consumer. Platform's promise is the acceptance test.

**The promise.** An agent pushes with plain Git. Its ticket merges fast and safely beside many others. A check reruns only when its result could change. A green is always backed by protected proof. A human can watch all of it and change none of it.

### Sharp

| Requirement                                                                          | Why Platform needs it                                                 |
| ------------------------------------------------------------------------------------ | --------------------------------------------------------------------- |
| Every verb in a build a library consumer can call                                    | Platform is the first consumer (4.0)                                  |
| Compose a queue candidate from several branches, and report each conflict per branch | The queue (4.5). Sharp has no batch today                             |
| Run every merge verb on a bare repository fed by plain Git pushes                    | Decision 9. `undo` and the operation log assume Sharp moved every ref |
| Resolutions that the server keeps for every ticket of a repository                   | A conflict answered once stays answered (4.5)                         |
| Equivalence by meaning as a call CI can make, with comments equal (taxonomy A7)      | CI memory, step 1 (4.6)                                               |
| Symbol selection from a commit, with no working tree kept by the caller              | CI memory, step 2 (4.6)                                               |
| A stated cost and a load test for a host with many repositories and agents           | The forge is multi-repository. Sharp claims no load test              |
| A compile gate for TypeScript, or a named refusal                                    | The semantic merge gates Rust only (4.0)                              |

### ctl (forgectl, workctl, flowd)

| Requirement                                                                          | Why Platform needs it                                                                                                                      |
| ------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------ |
| A plan store a hosted service can read and write without linking a ctl crate         | Tickets (4.4). forgectl has no daemon and no API                                                                                           |
| Batch and queue records that every writer sees                                       | Many writers (4.4). They are node-local today                                                                                              |
| A serial queue first, then the failed-batch split wired                              | The queue (4.5)                                                                                                                            |
| Workflow registration by an authorized call, as an immutable version named by digest | Decision 5. An operator pins digests by hand today                                                                                         |
| FastEnv as a first-class sandbox for flowd, at parity with Docker                    | Decision 4. Docker is ctl's only sandbox at parity. A prototype step runner over the `fastenv` program exists, off by default (section 12) |
| A protected install that a host operator can stand up from a runbook                 | Decision 2. Every receipt so far is a developer profile                                                                                    |
| A receipt form that proves a reused check, bound to the run it reuses                | CI memory under P5 (4.6)                                                                                                                   |
| The rustc store freed by reference, and warmed from a landed candidate's build       | The build cache (4.7)                                                                                                                      |

### FastEnv

| Requirement                                                                                    | Why Platform needs it                              |
| ---------------------------------------------------------------------------------------------- | -------------------------------------------------- |
| CI jobs at parity with Docker, proven at grant tier                                            | Decision 4                                         |
| A shared read-only volume and a writable volume in one job, with a proven reflink between them | The build cache (4.7)                              |
| A record of the files a step reads                                                             | CI memory for checks that are not Rust tests (4.6) |
| The org VM tier, when two organizations must share a host                                      | PRD P22. Not needed for the prototype              |

### Melt

| Requirement                                                  | Why Platform needs it                                       |
| ------------------------------------------------------------ | ----------------------------------------------------------- |
| A flow that can run a command step through FastEnv           | Workflows (4.2). A Melt flow refuses `run` and `wait` today |
| Generated surfaces that can draw the forge's read-only pages | Decision 1, the end state                                   |

### Platform's own work

The trunk rule on protected refs. A system actor and a billing rule for queue runs. A read-only project member role for a browser. The branch, commit, ticket, queue and cache operations in the catalog. The four pages and their page model. A storage price.

## 6. Features

This is the feature list. Each row becomes one plan feature in the product that owns it, with Platform named as the consumer. Each feature makes the dated canon edit of section 7 that it needs, as its first criterion. Each one carries tests and a defeat run when it is built. The seam column names where the Hero Pass left its scaffold.

Build order: the record feature first, then the serial queue path (rows marked 1), then CI on FastEnv and the build cache (2), then CI memory (3), then pages (4). Chapter 10's evidence sets that order: the queue pays most.

### Platform

| Feature                                  | Outcome                                                                                                                                              | Seam                                                                             | Wave |
| ---------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------- | ---- |
| `platform-forge-strategy-record`         | The eleven decisions are in the engineering strategy, the PRD and `scripts/product-deps.toml`. "MicroVM" has one meaning                             | documents only                                                                   | 0    |
| `platform-forge-branch-and-commit-lists` | An agent lists branches and commits. A commit row is a short id and a subject                                                                        | `platform/src/forge/code.rs`                                                     | 1    |
| `platform-forge-trunk-rule`              | Only a queue landing moves trunk. A direct push is refused by name                                                                                   | `platform/src/forge/code.rs`, `platform/src/refs.rs`                             | 1    |
| `platform-forge-tickets`                 | An agent opens, edits, lists and closes tickets through the ctl adapter. A ticket shows its write set and overlaps                                   | `platform/src/forge/tickets.rs`                                                  | 1    |
| `platform-forge-queue-actor-and-billing` | A queue run is filed by `system:forge-queue` and billed to the tenant, with the entering agent named                                                 | `platform/src/forge/members.rs`                                                  | 1    |
| `platform-forge-serial-queue`            | A ticket enters the queue. The queue tests trunk plus the tickets ahead plus this one, and lands a green candidate by compare-and-swap               | `platform/src/forge/queue.rs`                                                    | 1    |
| `platform-forge-questions`               | A conflict Sharp cannot settle is a named question. The ticket's agent answers it by API                                                             | `platform/src/forge/queue.rs`                                                    | 1    |
| `platform-forge-workflow-registry`       | An agent registers a workflow. It is stored as an immutable version named by its digest                                                              | `platform/src/forge/workflows.rs`                                                | 2    |
| `platform-forge-ci-lists`                | An agent lists workflows and runs                                                                                                                    | `platform/src/forge/ci.rs`                                                       | 2    |
| `platform-forge-build-store`             | Every CI job gets the store. The API reports size, hit rate and bytes per ticket. Stored bytes have a price                                          | `platform/src/forge/build_cache.rs`                                              | 2    |
| `platform-forge-ci-memory`               | A check reruns only when protected flowd cannot prove a reuse                                                                                        | `platform/src/forge/ci_memory.rs`                                                | 3    |
| `platform-forge-project-reader-role`     | A paired browser can hold a read-only project role                                                                                                   | `platform/src/forge/members.rs`                                                  | 4    |
| `platform-forge-pages`                   | Four read-only pages, drawn from page models                                                                                                         | `platform/src/forge/pages.rs`                                                    | 4    |
| `platform-forge-agent-pages`             | An agent sets a project's look and one read-only board. Melt accepts and draws the board. One feature, because it changes Melt and Platform together | `platform/src/forge/views.rs`, `melt/crates/melt-ui/src/read_only_page/board.rs` | 4    |

### Sharp

| Feature                                   | Outcome                                                                                         | Seam                        | Wave |
| ----------------------------------------- | ----------------------------------------------------------------------------------------------- | --------------------------- | ---- |
| `sharp-forge-verbs-for-library-consumers` | A library consumer calls every merge verb. No flag hides them                                   | `crates/sharp/src/forge.rs` | 1    |
| `sharp-forge-plain-push-merge`            | Every merge verb works on a bare repository fed by plain Git pushes                             | `crates/sharp/src/forge.rs` | 1    |
| `sharp-forge-compose-candidate`           | Sharp composes a queue candidate from several branches and reports each conflict per branch     | `crates/sharp/src/forge.rs` | 1    |
| `sharp-forge-server-resolutions`          | A resolution is kept for every ticket of a repository                                           | `crates/sharp/src/forge.rs` | 1    |
| `sharp-forge-typescript-gate`             | TypeScript has a merge gate, or a named refusal                                                 | `crates/sharp/src/forge.rs` | 1    |
| `sharp-forge-load-test`                   | Sharp states its cost on a host with many repositories and agents                               | `crates/sharp/src/forge.rs` | 2    |
| `sharp-forge-equal-by-meaning`            | CI can ask whether two sources are equal by meaning. A comment-only edit is equal (taxonomy A7) | `crates/sharp/src/forge.rs` | 3    |
| `sharp-forge-select-from-commit`          | Symbol selection runs from a commit, with no working tree kept by the caller                    | `crates/sharp/src/forge.rs` | 3    |

### ctl

| Feature                                      | Outcome                                                                         | Seam                                          | Wave  |
| -------------------------------------------- | ------------------------------------------------------------------------------- | --------------------------------------------- | ----- |
| `ctl-hosted-plan-adapter`                    | A program that ctl owns serves a project's plan over HTTP to Platform           | `ctl/crates/core/src/hosted_plan.rs`          | 1     |
| `ctl-shared-batch-and-queue-records`         | Every writer sees batch and queue records                                       | `ctl/crates/core/src/hosted_plan.rs`          | 1     |
| `ctl-serial-queue-for-hosted-plan`           | forgectl's queue serves a hosted plan, serial first                             | `ctl/crates/core/src/hosted_plan.rs`          | 1     |
| `flowd-protected-install-on-hosted-platform` | A protected flowd runs on the Platform host. It is in the plan today            | `ctl/crates/sandbox/src/protected_runner.rs`  | 1     |
| `flowd-workflow-registration-by-call`        | An authorized call registers a workflow as an immutable version named by digest | `ctl/crates/flowd-protocol/src/forge_host.rs` | 2     |
| `flowd-fastenv-sandbox-parity`               | flowd runs CI on FastEnv at parity with Docker                                  | `ctl/crates/sandbox/src/backend.rs`           | 2     |
| `rustc-cache-warm-from-landed-candidate`     | A landed candidate's build warms the store. No other build writes it            | `ctl/crates/rustc-cache/src/live_refs.rs`     | 2     |
| `rustc-cache-free-by-reference`              | An entry no live commit uses is freed                                           | `ctl/crates/rustc-cache/src/live_refs.rs`     | 2     |
| `flowd-reuse-receipt`                        | Protected flowd signs a receipt for a reused check, bound to the run it reuses  | `ctl/crates/flowd-protocol/src/forge_host.rs` | 3     |
| `ctl-failed-batch-split-wired`               | A failed batch splits by itself. Each split is checked again                    | `ctl/crates/core/src/lanes.rs`                | later |

### FastEnv

| Feature                         | Outcome                                                                                           | Seam                             | Wave |
| ------------------------------- | ------------------------------------------------------------------------------------------------- | -------------------------------- | ---- |
| `fastenv-ci-parity-with-docker` | A CI job runs on FastEnv at parity with Docker, proven at grant tier                              | `crates/fastenv/src/forge_ci.rs` | 2    |
| `fastenv-build-cache-volumes`   | One job holds a shared read-only volume and a writable volume, with a proven reflink between them | `crates/fastenv/src/forge_ci.rs` | 2    |
| `fastenv-step-read-record`      | FastEnv records the files a step reads                                                            | `crates/fastenv/src/forge_ci.rs` | 3    |

### Melt

| Feature                           | Outcome                                                           | Seam                                         | Wave |
| --------------------------------- | ----------------------------------------------------------------- | -------------------------------------------- | ---- |
| `melt-runtime-forge-jobs`         | Platform plans a forge job through Melt and names no FastEnv type | `melt/crates/melt-runtime/src/forge_jobs.rs` | 2    |
| `melt-flow-command-step-run-port` | A flow runs a command step as a FastEnv job                       | `melt/crates/melt-flow/src/run_port.rs`      | 2    |
| `melt-ui-read-only-page-surface`  | A generated surface draws a read-only page model                  | `melt/crates/melt-ui/src/read_only_page.rs`  | 4    |

**Not features of the prototype.** The org VM tier. A store shared between organizations. An event feed. Batches and lanes beyond the serial queue.

## 7. Conflicts with canonical documents

Each needs a dated edit in the document it changes. The feature of section 6 that needs the edit makes it. The strategy requires that: an owner decision is recorded in the canonical document it changes. `platform-forge-strategy-record` makes the edits no other feature owns.

| Document                                                                                                      | Today                                                                                                                                                                                                | This plan                                                                                                                               |
| ------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------- |
| `docs/engineering-strategy.md`, sections 1, 2 and 5                                                           | Platform's job is to make the loop truthful. Sharp is outside the shortest path, rank 700                                                                                                            | The forge thesis, and Sharp as its engine                                                                                               |
| `docs/engineering-strategy.md`, the Sharp row of the orphan code table                                        | Merge verbs stay behind a cargo feature until a land-gate fix lands. The named consumer is the code-aware merge path                                                                                 | Platform is the first consumer                                                                                                          |
| `docs/engineering-strategy.md`, Stage 4 item 2, and `ctl/docs/architecture.md`                                | Docker is the CI focus and ctl's only sandbox. FastEnv is an optional switch (1 November 2026)                                                                                                       | CI and workflow jobs run on FastEnv                                                                                                     |
| `platform/docs/architecture.md`, CI rules 1 and 2                                                             | Every CI operation names the `docker` sandbox. Native FastEnv CI is not at parity                                                                                                                    | CI runs on FastEnv                                                                                                                      |
| `platform/docs/architecture.md`, CI rule 4                                                                    | One receipt, one green request                                                                                                                                                                       | CI memory reuses a result across tickets                                                                                                |
| `docs/engineering-strategy.md`, "Per-check evidence carry-forward" and "Symbol-level merge runs"              | Shadow only. Reuse only against the same feature's earlier green. Selection gates after an owner-approved shadow report                                                                              | The product gates merges on reuse and selection                                                                                         |
| `docs/engineering-strategy.md`, "Features merge serially"                                                     | Serial merges, batches composed by hand                                                                                                                                                              | A queue, later with batches and automatic splits                                                                                        |
| `platform/docs/architecture.md`, "Protected refs"                                                             | A fast-forward push to a protected ref lands. Lifting a protection is a role on the paired browser                                                                                                   | Only the queue moves trunk. The browser changes nothing (decision 6)                                                                    |
| `platform/docs/prd.md`, "Product"                                                                             | The onboarding page is the one fixed human surface                                                                                                                                                   | Fixed forge pages for the prototype, generated later                                                                                    |
| `platform/docs/prd.md`, P15, `platform/docs/onboarding.md`, "Browser roles", and `platform/docs/ui-scheme.md` | A browser holds one role, `billing`. The browser catalog holds no project data                                                                                                                       | A browser can hold a read-only project member role                                                                                      |
| `platform/docs/prd.md`, "Service independence"                                                                | Four services: `audit`, `ci`, `task`, `app`                                                                                                                                                          | Tickets and the queue need a service name, or join source control                                                                       |
| `platform/docs/billing.md`                                                                                    | One unit per succeeded request. Each usage row names an agent. No storage price                                                                                                                      | A queue run with no agent. Reused checks. Stored bytes                                                                                  |
| `platform/docs/prd.md` and `platform/docs/architecture.md`, the word "microVM"                                | Used for both the rootless runtime and the Firecracker tier                                                                                                                                          | One meaning, stated                                                                                                                     |
| `ctl/docs/prd.md`, section 5, and `multimaster-forge.md`                                                      | A hosted forge, a web UI, a daemon and an API are out of scope for ctl                                                                                                                               | Platform owns the hosted forge and its pages                                                                                            |
| `ctl/docs/architecture.md`                                                                                    | An operator pins workflow digests in flowd's policy, out of band                                                                                                                                     | An agent registers a workflow by API                                                                                                    |
| `melt/crates/melt-flow/Cargo.toml`                                                                            | Its header called the consumer an open owner decision. "Orphan code decisions, 13 November 2026" in `docs/engineering-strategy.md` had settled it, deduced from canon: Melt apps that Platform hosts | The forge is not its consumer. A Melt app's command step can run as a forge job (`melt-flow-jobs`). Workflows of the forge run in flowd |
| `crates/sharp/docs/git-backed-design.md`, section 2.4                                                         | Owner decision, 14 October 2026: neither users nor agents run `git`                                                                                                                                  | Agents push with plain Git (decision 9)                                                                                                 |
| `crates/sharp/README.md`                                                                                      | Merge verbs sit behind a cargo feature                                                                                                                                                               | The forge needs every verb in a build Platform can call                                                                                 |
| `scripts/product-deps.toml`                                                                                   | Platform may link Melt, Wham, Studio and CCSD only                                                                                                                                                   | Platform's row gains `sharp` (decision 8). Sharp's design already permits a Superfield crate to depend on it                            |
| `crates/sharp/docs/merge-conflict-taxonomy.md`, A7                                                            | Decided, and the code has not converged                                                                                                                                                              | Comment equivalence is built                                                                                                            |
| `ctl/docs/technical/rustc-cache.md` and the strategy's compile store rule                                     | Only a clean tree at trunk's commit writes the store, in its own warm build. Freed by a size budget                                                                                                  | The landed candidate's build warms it. Freed by reference                                                                               |

Decision 24 adds one conflict, recorded 24 December 2026. `docs/engineering-strategy.md`, "Symbol-level merge runs", says symbol selection gates a merge only after the owner approves a shadow report. On the prototype branch a project's own setting, `prototype_select_checks`, lets a selective run land a candidate with no such report. It is off by default. It is a deduction from decision 24, which the owner may overrule.

Decision 22 adds one conflict, recorded 24 December 2026. `platform/docs/ui-scheme.md` says "Only the owner publishes or revokes", with the recovery key's proof. On the prototype branch an agent session with `git:write` publishes a project's page document with no owner proof. It is a deduction the owner may overrule. Decision 22 in section 3 has the reason and the canon lines. The same day's edits are in `platform/docs/ui-scheme.md`, `platform/docs/prd.md`, `platform/docs/architecture.md`, `platform/docs/onboarding.md`, `platform/docs/billing.md`, `docs/engineering-strategy.md` and Melt's `docs/design/ui.md` and `docs/decisions.md`.

The PRD's service catalog already supports this plan. Its "Source control" row names plans, claims and merges on forgectl. Its "MicroVMs" row names CI as a run bound to a commit and a workflow digest.

"Planner only" governs this repository's own development loop. It does not govern the product.

## 8. Risks

By decision 11 these are not reasons to cut scope. Each names the component work that carries the most uncertainty.

- **Sharp carries the plan and is the least proven part.** Its merge verbs have two consumers, Platform and `sharp compose-candidate` for ctl, and neither has ever run them. Its gate proves compilation only. It has no server and no load test, and its batch (`compose_candidate`) is untested.
- **CI memory conflicts with the receipt rules** that make a green trustworthy. Its measured payoff in this repository is small.
- **CI on FastEnv has no parity proof.** Canon rates a FastEnv CI backend as a second unproven runtime on the critical path.
- **A protected flowd with no second user id is written and not accepted by anyone yet.** The owner refused a second user id on 25 November 2026 and asked to refactor whatever needs one. A separate CI machine is not an owner requirement. The refactor runs flowd as a closed account, and root keeps the receipt key. It protects less than a user of its own does: a process of the same account that a trusted unit starts shares flowd's uid. flowd needs the Docker group, which leads to root and the key, so git runs in a unit of its own without that group, and a lost check means a new key. Whether that meets the owner's rule has not been asked. No host qualifies today. It covers Docker jobs only, and decision 4 puts CI on FastEnv.
- **forgectl has no way in for a hosted service.**
- **A host needs the fastenv host grant**, or FastEnv refuses by name.
- **The build cache saving depends on the host filesystem.**
- **Symbol selection costs 12 to 30 seconds and about 2 GB** per change on this repository.
- **The Hero Pass proves nothing.** It compiles and runs nothing. A stub is not implementation evidence.

## 9. Out of scope for the prototype

File trees. Commit metadata. Log browsing. Configuration pages. Any browser action that changes state. Human review. Dave, billing prices and app hosting stay as they are. Two organizations on one host. A build store shared between organizations. An event feed.

## 10. Working defaults

None of these is an owner decision. Each is cheap to change, so the draft picks one.

1. **Ticket template.** The fields forgectl already holds. A project adds its own templates through the API.
2. **Queue policy.** A serial queue first. Batch size, longest wait and split budget arrive with batching, per project, through the API.
3. **Metering.** A filed run is one unit, as today. A reused check is recorded and adds no unit.
4. **Languages.** CI memory by meaning covers Rust first. Every other language gets byte-level memory.
5. **Write sets.** A write set computed from pushed commits is exact. Reads are unknown, so overlap warnings use writes only. A partial trace cannot prove two tickets independent.
6. **Events.** Agents poll.

## 11. Path

1. This document holds the feature list (section 6). Done, 22 December 2026.
2. A second Hero Pass took its scope from section 6 and named each feature in its breadcrumbs. Done, 22 December 2026. It is not implementation evidence.
3. The owner promotes features from section 6 into the plan.
4. Each feature is built normally, with tests, and makes its canon edit first.

## 12. Demo on the development host

Decision 13 asks for it.

- **Goal.** The owner opens the four pages in a browser and follows one project: its code, its CI runs, its tickets and its queue.
- **How.** `melt deploy` with a spec of its own, as `platform/docs/operator-runbook.md` says. Platform runs with Postgres beside it. `PLATFORM_FORGE_CONFIG` turns the forge on.
- **Data.** One project, one repository, a few pushed branches, a few tickets and a queue. An agent makes all of it by API and plain Git.
- **Limits.** One user id, no root and no system-wide install. Nothing of another project on the host is touched. What needs a flowd or a protected receipt shows a named refusal.
- **Standing.** A demo is not a test. It proves nothing about the product.
- **CI on the demo, 23 December 2026.** The host's Docker daemon started no container, for any user. Decision 4 already puts CI on FastEnv, so the demo's flowd runs its steps there. Deduced from canon and the code, not decided by the owner:
  - **Chosen:** a step runner in flowd over the `fastenv` program (`fork`, `exec`, `discard`), selected by `step_runtime` in flowd's configuration, off by default, for a developer install only. flowd keeps the attempt, the record and the receipt, so Platform's receipt check and ctl's landing proof are unchanged. `scripts/product-deps.toml` lets ctl link no FastEnv crate, so the boundary is a program, as `sharp compose-candidate` is for Platform.
  - **Not chosen: ctl's native backend** over FastEnv's version 1 server. Its readiness check needs a hard disk bound. FastEnv proves one only on a volume filesystem mounted with project quotas, which is an operator's step as root. The host has none.
  - **Not chosen: `melt_runtime::forge_jobs`.** It is Platform's way to FastEnv, and a job of it has no flowd receipt. A landing needs flowd's receipt.
  - **Not chosen: Melt's unprivileged launcher.** It has no namespaces, and Melt has no command that runs one job.
  - **What ran.** One run of the candidate of ticket `count-lines` passed, and `queue.land` landed it as unprotected. Ran once, no test.
  - **Isolation of a step, 23 December 2026 (decision 4, checklist "Next, in order" item 4).** Deduced from FastEnv's canon, not decided by the owner:
    - **No secret in a step.** `crates/fastenv/docs/prd.md` section 4.6: "Secrets must not be ambient — they must not be baked into base images, mounted from host directories, or delivered as environment variables readable by the agent process. They must be brokered: scoped to the requesting agent, redeemed at point of use, and expired after use." Its section 6 lists "Mounting host credentials or `~/.ssh` into agent environments" as a non-goal. No broker is built for a CI step. So the forge refuses a flow file whose step declares `secrets:`, as `ci_step_secret_refused`, with next steps. Nothing was built to hand a step a secret.
    - **No Docker API in a step.** The same document, N-5: "It never requires membership of the `docker` or `kvm` group." `redesign-architecture.md` I-5 has a job's seccomp filter deny `mount`, `unshare`, `setns` and any `CLONE_NEW*`, so a job starts no container. The forge refuses `capabilities: docker_api` and `nested_containers` as `ci_step_docker_api_refused`. Nothing was built to give a step a Docker socket.
    - **No network in a step.** `redesign-architecture.md` I-3: "Network namespace with loopback only. No route to the host or the node registry, and no route out at all. The one crossing is the bounded TCP relay". The relay belongs to the version 1 server and an operator's table. The prototype's steps run through `fastenv exec`, which grants none. So a step has no network, and `capabilities: network` is refused as `ci_step_network_refused`.
    - **An observed disk bound, and no hard one.** The PRD's section 0.3 gives a hard bound only on a sized tmpfs or on project quotas, and has a host without one refuse the hostile-writer profiles by `disk:hard`. The host's volume has no project quotas, and the installed launcher sizes no tmpfs. So the step profile is a new name, `ci-step`, with an observed bound, and `fastenv exec` refuses `ci-isolated` and `native-agent-proxy` by `disk:hard`.
    - **Accounting is shown and not billed.** `platform/docs/billing.md` has one CI meter, the `run`. CPU time, memory and bytes written are on the run's record and in no usage row.
    - **What ran.** A new organization's steps under the profile, one inside every limit and one past each of disk, memory and processes, a step that found no network, and a step that found no file of the host or of another organization. Ran on the demo, no test.
  - **A project an agent made itself, 23 December 2026 (decision 21).** An outside agent's key made a project and a repository through the public address. It pushed the guide's example flow file, registered it, ran it green, chose it as the landing workflow, opened a ticket and entered the queue. The queue ran the candidate by itself, and `queue.land` landed it as unprotected. A direct push to `main` was then refused. No operator touched the project. Ran once, no test.
  - **What the rule needs on a host, found on the demo.** Platform's container must be allowed flowd's port. A landing asks flowd's gate over flowd's Unix socket, so `project_plans.flowd.gate_socket` names it. Melt's unprivileged tier translates the paths of file calls and not a socket's address, so the demo names the host path of a hard link in the data volume.
  - **Defects seen on the way, not fixed.** flowd keeps an attempt whose runtime it cannot confirm gone as `unknown`, and that attempt holds its project's one slot with no command that frees it. The first self-made project is stuck so. Platform's flowd adapter then repeats the refused begin and reports `execution not found`, which hides the real refusal. `melt deploy` does not see a change of `ports` alone. A FastEnv helper process stayed in uninterruptible wait for 33 minutes while the host's disk was saturated, and its cause was not found.
  - **Fixed after, 23 December 2026, compile only, untested, ran once on the demo.** (1) The unknown attempt. The step ran 900 seconds, the runner killed it, and a FastEnv helper in uninterruptible wait kept the process group alive. flowd counted its 300 second reconcile budget from the start of the step, so the attempt became `unknown` at the first look. flowd now counts from the moment of doubt, looks at an unknown attempt's runtime again at every tick and start, and ends the attempt once the runtime is confirmed gone, never as a pass (`ctl/docs/technical/daemon.md`). `CancelExecution` asks for that at once. Platform's flowd adapter says in a queued run's report what it waits for, and asks flowd to end the attempts its finished runs left. An agent sees `waiting` in `requests.get`, and `requests.cancel` of the earlier run answers `already_terminal` and passes the cancel on. The guide's FAQ says so. (2) The Postgres restart. `melt deploy` took one failed probe of the running Postgres for unhealthy, while CCSD's disk syncs took 4 to 5 seconds against a probe limit of 2. It stopped Postgres with `SIGTERM`, which Postgres does not finish while a client is connected, and killed it after the grace time. Melt now probes a live service again for its health deadline before it replaces it, and stops a container with its image's own stop signal (`melt/docs/design/deploy.md`, "One run").
  - **The public origin, 23 December 2026 (owner instruction).** The demo answers at `https://demo.superfield.co` through a named tunnel. A call on any other host gets `421 wrong_origin` with the origin and the guide's URL, because a challenge, a pairing URL and the browser's cookie name the one origin (`one_origin_layer` in `platform/src/edge.rs`). `/health` answers on every host. Compile only, untested.
  - **Sharp in the queue with three agents, 23 December 2026.** Ran on the demo, no test. `project_plans.sharp` turned Sharp on for every plan service. Three separate agents of one organization took 12 tickets through one project's queue. The line is serial: only the head has a candidate. A conflict parked the head with a question, the ticket behind it landed 67 seconds later while the question was open, and the parked ticket's agent answered and landed. Two lines that two tickets add at one place merge with no question, which plain Git would not do. Defects found and fixed, compile only, untested: a ticket whose branch was behind trunk got a green candidate that never landed (`branch-behind`), a candidate of an earlier entry showed a run that lands, the ledger and the run list named no agent, and a scrubber broke characters outside ASCII. flowd's lease is now written from the clock after a step, so a step longer than the lease no longer abandons its attempt.
  - **What it is not.** Parity. Section 5 still owes `flowd-fastenv-sandbox-parity` and `fastenv-ci-parity-with-docker`.

## 13. Sources

**Read in full:** `platform/docs/prd.md`, `platform/docs/architecture.md`, `platform/docs/ui-scheme.md`, `platform/docs/onboarding.md`, `platform/docs/billing.md` and `platform/AGENTS.md`. `docs/engineering-strategy.md`. `docs/technical/code-aware-sdlc.md`. Every chapter and appendix of `docs/technical/agentic-development/`. `ctl/docs/prd.md`, `ctl/docs/architecture.md`, `ctl/docs/technical/multimaster-forge.md`, `statemachine-dsl-unification.md` and `rustc-cache.md`. In `crates/sharp`: `README.md`, and in `docs/`: `git-backed-design.md`, `branch-semantics.md`, `merge-conflict-taxonomy.md`, `git-interop.md`, `projections.md`, `write-time-mergeability.md`, `server-config.md`, `server-operations.md`, `scale-limits.md`, `monorepo-isolation.md`, `client-architecture.md`. `melt/docs/design/flow.md`. `crates/fastenv/docs/ci-job-manifest-schema.md`.

**Read in part:** `crates/fastenv/docs/prd.md` (section 0), `service-seam.md` (overview, mounts, volumes, the workctl turn), `ext-vm-design.md`.

**Not yet read:** `crates/fastenv/docs/redesign-architecture.md`, `platform/docs/operator-runbook.md`, `ctl/docs/technical/control-flow-design.md`, `melt/docs/decisions.md`.
