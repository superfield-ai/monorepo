# Forge build checklist

What remains to build for the [forge prototype](forge-prototype-plan.md), as of 23 December 2026. Tests, load measurements and proving runs are left out. [coverage.md](forge-hero-pass/coverage.md) says what each feature does today.

**A tick means the code is written, connected and compiled. It never means tested.** No test, gate or proving run was made on any of it, and no part of it was ever started. Everything is off until an operator configures it. A line under an open box says what is left.

This is a working list for the prototype branch. It is not a tracker. The feature ids are in section 6 of the plan. Lines marked "no feature yet" have none.

## Next, in order

Owner, 23 December 2026: "let's do your 4 open items next, and add that UI engine as a fifth one." A tick here means it ran on the demo. It never means tested.

- [x] **1. Sharp in the merge queue, with many agents.** Ran on the demo, no test, 23 December 2026. `project_plans.sharp` in the forge configuration turns Sharp on for every plan service Platform starts. It is off by default. Sharp needs a sandbox for a tree with a gate, and the demo has none: with `gate_by_queue_run` flowd's run of the candidate is the gate, and without it Sharp still refuses. Three separate agents of one organization landed 12 tickets on one project through the public address. A ticket behind a conflict landed while the question was open. The conflicting ticket's agent settled it itself, once by a merge and twice by `queue.answer`. Two stale greens were refused at `queue.land`. The organization is billed, and each usage row names the agent that entered the ticket. The agents found seven defects, all fixed and run again. Left: a question shows no conflicting text, the pages name no agent and no composer, and a run of a candidate that never lands is a usage row. Evidence: `evidence/three-agents/transcript.md` in the demo's folder.
- [x] **2. CI memory.** CI runs only when behavior could have changed. Ran on the demo, no test, 24 December 2026. It is prototype only and off by default.
  - Owner, 24 December 2026 (decision 24): CI memory "doesn't need to remember runs. It needs to have a trace from sharp of what changed and waht needs to run." The user gives an optional map of boundaries outside the syntax tree.
  - Built: `sharp ci-trace` selects from a pushed commit and trunk. The map is `.forgectl/boundaries.yaml`, read from trunk. A step with `select: rust-tests` runs the selected tests or is recorded as `not_reached`. Each run stores and shows the trace. `force_full_run` runs everything. A landing on a selective run says so and names the trace.
  - Deduced, not decided by the owner: the map's path and format, that a ticket which changes the map runs everything, that an entry only adds checks, the `select:` word on a step, the trunk commit pinned at admission, the landing rule, and the setting `prototype_select_checks`. The setting departs from canon's rule that selection gates a merge only after an approved shadow report. Decision 24 in the plan lists each.
  - Turned on by: `ci.set_selection` for the project, and `step_runtime.sharp_selection` in flowd's configuration. Without the second, a run that asks runs everything and says why.
  - Measured there, on a workspace of two crates and 11 tests: a private function change ran 5 tests, a comment-only change ran none, a JSON change ran 3 by its map entry, a Python change ran 1 by its map entry. An unmapped file, a change of the map and a forced run ran all 11. A ticket that dropped a map entry and changed the mapped file ran everything, failed, and did not land. Eleven tickets in all, ten landed.
  - It cost time: the trace took 3.1 to 12.9 seconds where it walked the graph, and a full test step took 0.5 to 3.4 seconds. Selection was slower in every case on this small project.
  - One trace took 993.8 seconds: a FastEnv helper sat in uninterruptible disk wait for 16 minutes on the loaded host before Sharp started. Not fixed.
  - Left: no test of any of it. The receipt does not hold the trace. A step that did not run counts as passed in the receipt. The operator must name a Rust image for each project. Only Rust tests are selectable. No larger project was measured. Evidence: `evidence/ci-trace/transcript.md` in the demo's folder.
  - The lines below describe the earlier approach, which stays in the code and off.
  - Ran on the demo, no test, 23 December 2026: flowd predicts in shadow for every step of every run, from the `inputs:` a step declares in its flow file and from FastEnv's record of the files the step opened. `ci.memory_log` and the CI page show each prediction against what happened, the hits, the misses, the seconds a reuse would have saved, and what the approval rule still misses. The guide says how to build a project for it.
  - Measured there: 12 runs and 48 steps of one project. 29 steps were predicted reusable, 28 rightly. 261 of 363 step seconds would have been saved. A README-only ticket, a code ticket and an unrelated-file ticket each ran twice.
  - One miss, made on purpose: a step that tests for a file it does not declare was predicted reusable after that file was removed, and failed. flowd named the cause and stopped predicting that step. The record sees opens and folder listings. It does not see a stat or an existence test.
  - Left: skipping. It needs 14 days of clean predictions, the owner's approval, a protected install, and a rule in canon for a registered workflow version, which canon does not have. No approval was written. Left too: a record of lookups, so that a wrong declaration is seen before it misses.
- [x] **3. The build cache.** The answer to Rust caches that fill the storage. Ran on the demo, no test, 23 December 2026.
  - One organization has one store, limited to 2 GiB. A build of each new commit of trunk fills it, filed by the worker with the landing workflow. Every other job has the store mounted read-only and writes a store of its own, which Platform counts and removes. The QUEUE page and `cache.stats` show the size, the limit, the hits and each build.
  - It is prototype only and off by default: `build_store.flowd_builds` in the forge configuration, and `step_runtime.build_store` in flowd's. flowd's prototype step runtime does the mounting. `build_cache::job_mounts` still refuses, because FastEnv is not at parity.
  - Measured there, on a Rust project with 15 vendored public crates: the first build of trunk compiled 18 crates in 84 step seconds and added 24.7 MB. A ticket's job that changed one file borrowed 34 crates, compiled 1 in 6 step seconds and wrote 117 kB of its own. After 4 tickets the store held 24.7 MB. One target folder is 150 MB.
  - A ticket's job that tried to write the store was refused by the read-only mount. The store's files were the same before and after.
  - Stored bytes are metered by the hour. A demo price of 10 minor units for a `gb-month` was loaded by hand, because canon holds none. No ledger row exists yet: a whole unit is 10^9 bytes for 730 hours.
  - Left: the host's file system is ext4, so every hit is a copy. A crate source reaches the build only as a vendored folder. FastEnv's exit takes from 30 seconds to 5 minutes on this loaded host. A step's output was not readable by its agent then. Item 4 made its end readable.
- [x] **4. CI isolation in FastEnv.** Ran on the demo, no test, 23 December 2026. Evidence is `evidence/ci-isolation/transcript.md` in the demo folder.
  - Every step runs under one named profile, `ci-step`, which `fastenv exec` serves and flowd asks for (`step_runtime.profile`, off by default). It bounds memory, processes, time, CPU time and disk. FastEnv refuses the profile when a bound is missing.
  - Measured there, by a new organization through the public address. A step inside the profile passed: 409 ms of CPU, 11 MB of memory at its peak, 5 processes, 8388608 bytes written. A step that wrote 3000 MiB was ended at 2186534924 bytes, 39 MB over the 2 GiB limit. A step that held memory was ended at 2 GiB after 3 kernel kills. A step that started 600 processes reached 512 and failed. Each failure names its limit.
  - The disk bound is observed, not hard. FastEnv walks the checkout and the writable mounts about ten times a second. A hard bound needs project quotas on the volume, which an operator mounts as root. The host has none.
  - A step has no network. It saw loopback only and no route: the server's own address did not resolve, and an address on the internet answered "Network unreachable". Canon's one bounded way out is an endpoint an operator declares on FastEnv's version 1 server, which this path does not use.
  - Deduced from canon, not decided by the owner: a step gets no secret and no Docker API. FastEnv's PRD section 4.6 says "Secrets must not be ambient — they must not be baked into base images, mounted from host directories, or delivered as environment variables readable by the agent process. They must be brokered". Its N-5 says "It never requires membership of the `docker` or `kvm` group". `workflows.register` refuses a flow file that asks for either, by name, with next steps. Neither was built.
  - A step saw no file of the host or of another organization, no socket and no secret. Another organization's agent got 404 for the run, its logs and its results.
  - A run now says what ran it. `ci.sandbox` is `fastenv_exec`, and each step shows its limits and what it used, on the run, in `ci.runs` and on the CI page. The pinned word `docker` is shown apart as `sandbox_asked`. The numbers are not billed: canon has one CI meter, the run.
  - `requests.logs` now holds the end of each step's output, 16 KiB a step.
  - Left: a hard disk bound. A size for the job's temporary folder, which counts against memory today (deduced, not run). Bytes of block I/O, which the host does not delegate. CPU time and the wall clock ran by hand only, at 5 and 20 seconds. A secret broker and nest scopes, the only ways canon gives to a secret and to a container in a job. FastEnv signs nothing about a step. A job can read its launcher's command line, which names host paths.
- [x] **5. The UI engine.** Owner, 23 December 2026: "include the ability for the agent to style the pages and extend components for the human to view and follow along." Ran on the demo, no test, 24 December 2026. `pages` in the forge configuration turns it on. It is off by default. An agent sets one page document per project: three style tokens with fixed words, and one read-only board made of eight components. A fresh organization's agent read the guide through the public address, previewed a style with `pages.check`, stored it, published it and read it back. It then published a board with a note, a status, a key and value list, a list, a timeline and five tables. The tables showed the project's own tickets, queue line, branches and one green CI run. It rolled back once and went forward again. A scripted paired browser fetched the four styled pages and the board. Each page's policy header names the one style sheet by its hash and allows no script. Refused for real: a script, raw markup, a `javascript:` address, a remote address as a token value, a style key, `src`, `style` and `href` props, an `image` component, a form, the action component, an action, unknown token values, an unknown entity and field, a landing table without its receipt, reserved text, a hidden character and a document over 64 KB. A second organization's agent got `not_found` on all eight operations, and its browser got 404 on the board. Evidence: `evidence/ui-engine/transcript.md` in the demo folder.
  - Deduced, and the owner may overrule it: an agent session with `git:write` publishes, with no owner proof. `platform/docs/ui-scheme.md` says "Only the owner publishes or revokes." Decision 22 of the plan has the reason.
  - Found on the run and fixed: a board with `entities` as an object was refused with no reason an agent could act on, and the guide's example had that mistake. A refused or unchanged publish wrote an audit row. Three redeploys, releases 29 to 31.
  - Left: no real browser loaded a styled page, so no person saw the look or the 30 second reload. The Vamp, accessibility and two-width checks were not run for a board. The page store is in no backup. The rate limits and the caps on versions and entries were not reached. A session without `git:write` was not tried. A repeat of `pages.put` writes a second audit row. The owner's own organization has no look and no board until its own agent calls `pages.put` and `pages.publish`.

## Platform

The API, its worker and the pages are off until `PLATFORM_FORGE_CONFIG` names a file.

- [x] **Pages and API routes** for branches, commits, tickets, the queue and CI runs (`platform-forge-pages`, `platform-forge-branch-and-commit-lists`)
- [x] **Read-only browser access** for a paired person (`platform-forge-project-reader-role`)
- [x] **The ctl connection:** start the plan service, then use it for tickets, the queue and questions (`platform-forge-tickets`, `platform-forge-serial-queue`, `platform-forge-questions`)
  - An operator starts `forgectl-hosted-plan` for each project. Platform starts no plan service. With `--remote` it reads the branches agents push and publishes each candidate. No ticket template is stored, so applying one is refused by name.
- [x] **Trunk protection:** block direct pushes to trunk (`platform-forge-trunk-rule`)
- [x] **First push:** a rule for the first push to an empty repository (`platform-forge-trunk-rule`)
- [x] **Repository setup:** run Sharp's `prepare_plain_push` on each new repository (`platform-forge-serial-queue`)
- [x] **Workflow registration:** register, list and read workflows through ctl (`platform-forge-workflow-registry`)
- [x] **CI runs:** start runs and list their results (`platform-forge-ci-lists`)
- [ ] **Green results:** accept flowd's signed receipt, then land the candidate (`platform-forge-serial-queue`)
  - Left: a protected flowd to sign the receipt, on a host. Platform's side is written: it verifies the receipt, asks ctl to admit, then moves trunk.
  - For the prototype only, and off by default: Platform and ctl each take a developer install's receipt from the one key an operator names (`prototype_only_accept_unprotected_flowd_receipt`, `--prototype-only-landing-unprotected-key`, owner decisions 12 and 14). Compile only, untested.
  - Ran once on the demo, no test, 23 December 2026: one run of a queue candidate turned green on flowd's own receipt, and `queue.land` landed its ticket. The landing is recorded and shown as unprotected. The plan first refused it as `candidate_not_ready`, because the ticket had an open criterion. The agent ticked it and sent the call again.
  - The Docker daemon of the development host started no container that day. The run's steps ran through FastEnv's rootless runtime, by flowd's prototype setting `step_runtime` (see the ctl box below). The run's record said `sandbox: docker` then, because Platform wrote that constant. Since item 4 of "Next, in order" a run's `sandbox` is what flowd reported ran it, and a run from before has none.
  - Not done: the same for a project an agent creates by itself. Such a project has no flowd. It needs four things nobody built: flowd taking a project by call, a flowd session for each project's plan service and for the adapter, the landing workflow chosen by API, and the forge's per-project settings outside the operator's file.
  - Platform and ctl each take a closed-account receipt from the one key an operator names (`PLATFORM_CI_CLOSED_ACCOUNT_KEY`, `--landing-closed-account-key`), and from none by default.
  - One run serves both checks when a project has `one_run` and its plan service has `--landing-workflow`. ctl then reads the attempt from flowd and verifies the receipt itself. `attempt_readers` in flowd's policy lets ctl's own session read it. Without both, ctl asks flowd's v1 ledger and a candidate has to run twice.
  - A landing that was cut off between ctl's trunk and the remote's is finished with `queue.finish_landing`, also after the receipt's 24 hours. With `parks_failed_runs` a ticket whose run failed leaves the head of the line. A ticket that depends on it waits in its place, and the ones behind that one continue.
- [x] **CI memory:** use the answers of Sharp and flowd about which checks a change affects (`platform-forge-ci-memory`)
  - One read shows both answers, whether flowd is in `shadow` or `enforce`, and the reuse that answered the head commit's run, if one did.
  - Platform takes flowd's reuse receipt for a project with `reuse_decided_in`. Such a result bills nothing and lands nothing. Every check still runs today. Turning that on is the open box under ctl.
- [x] **Build storage:** call the cache's warm and free commands, then show its size (`platform-forge-build-store`)
  - One FastEnv job builds each new trunk commit and fills the store. No ticket's CI job reads the store yet: flowd runs those jobs, and `build_cache::job_mounts` refuses them until FastEnv is at parity. So the bytes each ticket added are answered as not known.
  - Prototype only, with `build_store.flowd_builds`: flowd's prototype step runtime mounts the store read-only in every job, and the worker files one run of the landing workflow for each new commit of trunk. Ran on the demo, no test (item 3 above).
- [x] **Queue billing:** charge a queue run to its tenant and name the entering agent (`platform-forge-queue-actor-and-billing`)
- [x] **Storage price:** meter stored bytes (`platform-forge-build-store`)
  - No price is in the source. Until an operator loads one, nothing is metered and nothing fills a store.
  - When a balance runs out, no new build starts and nothing is deleted. Whether bytes may be deleted, and when, is an open owner question (`platform/docs/billing.md`).

## FastEnv

- [ ] **The worker profile** that CI jobs need (`fastenv-ci-parity-with-docker`)
  - Left: a recorded run that proves `native-worker`. The server serves the profile today without one, and some cases of the profile's catalog have no body.
- [ ] **The ten gaps with Docker CI,** listed as `KNOWN_GAPS` in `crates/fastenv/src/forge_ci/parity.rs` (`fastenv-ci-parity-with-docker`)
  - Three are closed. Four close when the operator turns the setting on.
  - Secret files in a job and a Docker API in a job stay refused. FastEnv's PRD refuses both (section 4.6 and N-5), so the forge refuses both too, by name, when a flow file is registered. Deduced from canon, not decided by the owner. Ran on the demo, no test.
  - Where each gap stands for the forge's steps today is in a note above `KNOWN_GAPS`. Those steps run through `fastenv exec`, not the version 1 server the list is about.
  - Left: a readiness command inside a running job. It needs a new launcher and a new host grant.
- [ ] **flowd's steps on FastEnv** (`flowd-fastenv-sandbox-parity`)
  - Prototype only, and off by default: `step_runtime: {kind: fastenv_exec}` in flowd's configuration runs each attempt step as `fastenv fork`, `exec` and `discard` (`ctl/crates/flowd/src/step_fastenv.rs`, `ctl/crates/sandbox/src/fastenv_exec.rs`). It is a program boundary, so ctl links no FastEnv crate. Only a developer install may select it. Ran once on the demo, no test.
  - It uses FastEnv's command-line verbs, which build only with FastEnv's `redesign-pending` feature. It is not the version 1 server and not ctl's native backend. That backend needs a hard disk bound, which needs an operator to mount the volume filesystem with project quotas. The development host has none.
  - With `step_runtime.profile` every step runs under FastEnv's `ci-step` profile, and the attempt record holds what each step used and the end of its output (`step_runs`). A flow file that asks for a secret, a Docker API or a network is refused when it is registered. Off by default. Ran on the demo, no test.
  - Left: everything parity means. No network, no secrets, no environment, no image build and no hard disk bound in such a step. The independent watchdog does not stop one. FastEnv signs nothing about it.
- [ ] **A complete record** of the files each step reads (`fastenv-step-read-record`)
  - The build of trunk starts one, with `build_store.jobs.step_reads`, and `ci.memory` reads it.
  - Left: a way to pin a mount that is not empty. The build of trunk reads the tenant's store and starts with a folder in its build volume, so each of its records is incomplete.
  - A CI run of flowd's prototype step runtime has a record with `step_runtime.read_records` (`fastenv exec --read-record`). Ran on the demo, no test. It misses a stat and an existence test.

## ctl

- [ ] **CI for every project that Platform starts, by a rule** (owner decision 21, no feature yet)
  - Written: flowd's `hosted_projects` rule, `forgectl-hosted-plan --flowd-parent-credential` and `--landing-workflow-file`, `flowd_platform_executor --per-project-sessions`, Platform's `project_plans.flowd` and `queue.set_landing_workflow`. Compile only, untested. Ran once on the demo.
  - `platform/tests/forge_tenants.rs` runs two such projects with a test flowd: registration, the queue's run and a landing.
  - Left: every other test. No test shows that one project's session is refused another project.
  - Left: a command that frees the slot of an `unknown` attempt. One demo project is stuck without it.
  - Left: the adapter's repeat of a refused begin reports `execution not found`. Two runs of one project at once fail so, such as a build-store run and a queue candidate.
  - Left: a child session that replaces another cannot continue or cancel the first one's attempt.
  - Left: the v1 gate knows no admitted project, so a landing's gate takes the trunk's name from the request.
- [x] **Workflow registration over HTTP,** so that Platform can call it (`flowd-workflow-registration-by-call`)
- [x] **Sharp in the failed-batch split,** which still merges with plain Git (`ctl-failed-batch-split-wired`)
  - With `--sharp`. A split with another composer than the candidate's is refused. Sharp's gate needs the sandbox launcher that `SHARP_CHECK_SANDBOX` names, and it refuses without one.
- [x] **Lost tickets:** two `queue-add` commands at once can lose one on an unshared plan, at `ctl/crates/core/src/plan/sidecar.rs:1005` (no feature yet)
- [ ] **Real skipping of repeat checks** (`flowd-reuse-receipt`). On hold: it needs two weeks of predictions with no miss, then the owner's approval
  - Written, and off: flowd's `mode: enforce`, its receipt, ctl's adapter that asks for it, and Platform's verifier for it.
  - Left: the two weeks of predictions, the owner's approval in flowd's policy, and a `protected` flowd. A closed-account flowd signs no reuse.
  - Left: a program that writes the list of open flake audits for flowd. Without the list the checks run.
  - Left: a receipt for a gate that reuses some of its checks and runs the others. Today it is the whole gate or nothing.

## Melt

- [ ] **The link from flow command steps to forge jobs** (`melt-flow-command-step-run-port`)
  - Left: a Melt app that installs it. Deduced from "Orphan code decisions" in `docs/engineering-strategy.md`: melt-flow is for the Melt apps that Platform hosts, and not for Platform or ctl. The link is `melt/crates/melt-flow-jobs`. No program in this repository runs a flow with it, so a `run` step is still refused. Its job names now have the form FastEnv's operator socket admits.

## Sharp

Nothing remains to build for the prototype.

## Setup and documents

- [ ] **A protected flowd with no second user id.** Nothing can land through Platform without a protected flowd. Today's protected install asks for a system user of its own. The owner refused a second user id on 25 November 2026 and asked to refactor whatever needs one. The owner never asked for a separate CI machine: that was an agent's reading of the refusal (`flowd-protected-install-on-hosted-platform`)
  - Written: flowd runs as the one closed account a product already has, checks the host by name before it starts and before each signature, and signs `protected-closed-account` (`ctl/docs/technical/daemon.md` section 9.5). The installer has `--profile closed-account`. Its script was never run or parsed.
  - Written: flowd, which holds the Docker group, runs no git there. A second unit with no Docker group does, because git obeys files the account can write (`ctl/crates/flowd/src/git_apart.rs`).
  - Left: replacing the key after flowd reports a loss is an operator's step in section 9.5. Nothing enforces it.
  - Left: the owner's answer. Does a closed account meet the decision of 25 November 2026?
  - Left: a host that qualifies. It needs systemd 253 or newer, `kernel.yama.ptrace_scope` of 1 or more, and no agent or person at the account's uid. None does today.
  - Left: the same for FastEnv jobs. The profile covers Docker jobs only, and the forge's CI belongs on FastEnv.
- [ ] **Lifting the protection of a ref** (no feature yet)
  - Deduced: the tenant's owner, by proof of the recovery key, now that a browser commands nothing (`platform/docs/architecture.md`, "Protected refs"). The owner has not confirmed it.
  - Left: all of the code. Nothing lifts a protection today, and trunk's is never lifted.
- [x] **The forge decisions in the main documents** (`platform-forge-strategy-record`, and section 7 of the plan)
  - What the owner did not decide is marked there as deduced or as open.
