# Forge build checklist

What remains to build for the [forge prototype](forge-prototype-plan.md), as of 23 December 2026. Tests, load measurements and proving runs are left out. [coverage.md](forge-hero-pass/coverage.md) says what each feature does today.

**A tick means the code is written, connected and compiled. It never means tested.** No test, gate or proving run was made on any of it, and no part of it was ever started. Everything is off until an operator configures it. A line under an open box says what is left.

This is a working list for the prototype branch. It is not a tracker. The feature ids are in section 6 of the plan. Lines marked "no feature yet" have none.

## Next, in order

Owner, 23 December 2026: "let's do your 4 open items next, and add that UI engine as a fifth one." A tick here means it ran on the demo. It never means tested.

- [x] **1. Sharp in the merge queue, with many agents.** Ran on the demo, no test, 23 December 2026. `project_plans.sharp` in the forge configuration turns Sharp on for every plan service Platform starts. It is off by default. Sharp needs a sandbox for a tree with a gate, and the demo has none: with `gate_by_queue_run` flowd's run of the candidate is the gate, and without it Sharp still refuses. Three separate agents of one organization landed 12 tickets on one project through the public address. A ticket behind a conflict landed while the question was open. The conflicting ticket's agent settled it itself, once by a merge and twice by `queue.answer`. Two stale greens were refused at `queue.land`. The organization is billed, and each usage row names the agent that entered the ticket. The agents found seven defects, all fixed and run again. Left: a question shows no conflicting text, the pages name no agent and no composer, and a run of a candidate that never lands is a usage row. Evidence: `evidence/three-agents/transcript.md` in the demo's folder.
- [ ] **2. CI memory.** CI runs only when behavior could have changed. Every check still runs today, and predictions are only recorded.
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
  - Left: the host's file system is ext4, so every hit is a copy. A crate source reaches the build only as a vendored folder. A step's output is not readable by its agent. FastEnv's exit takes from 30 seconds to 5 minutes on this loaded host.
- [ ] **4. CI isolation in FastEnv.** Steps run on a prototype path with no network, no secrets, no image build and no disk bound. Left: the worker profile, the gaps in `KNOWN_GAPS`, and a step that FastEnv can account for. Two gaps (secret files in a job, a Docker API in a job) need an owner decision, because FastEnv's PRD refuses both.
- [ ] **5. The UI engine.** Owner, 23 December 2026: "include the ability for the agent to style the pages and extend components for the human to view and follow along." An agent styles its project's pages and adds views from a bounded set of components. No script, no raw markup and no remote asset ever reaches a browser. The design is being written from canon first.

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
  - The Docker daemon of the development host started no container that day. The run's steps ran through FastEnv's rootless runtime, by flowd's prototype setting `step_runtime` (see the ctl box below). The run's record still says `sandbox: docker`, because Platform writes that constant. That is untrue for this run.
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
  - Left: secret files in a job and a Docker API in a job. FastEnv's PRD refuses both, so closing either needs an owner decision.
  - Left: a readiness command inside a running job. It needs a new launcher and a new host grant.
- [ ] **flowd's steps on FastEnv** (`flowd-fastenv-sandbox-parity`)
  - Prototype only, and off by default: `step_runtime: {kind: fastenv_exec}` in flowd's configuration runs each attempt step as `fastenv fork`, `exec` and `discard` (`ctl/crates/flowd/src/step_fastenv.rs`, `ctl/crates/sandbox/src/fastenv_exec.rs`). It is a program boundary, so ctl links no FastEnv crate. Only a developer install may select it. Ran once on the demo, no test.
  - It uses FastEnv's command-line verbs, which build only with FastEnv's `redesign-pending` feature. It is not the version 1 server and not ctl's native backend. That backend needs a hard disk bound, which needs an operator to mount the volume filesystem with project quotas. The development host has none.
  - Left: everything parity means. No network, no secrets, no environment, no image build and no hard disk bound in such a step. The independent watchdog does not stop one. FastEnv signs nothing about it.
- [ ] **A complete record** of the files each step reads (`fastenv-step-read-record`)
  - The build of trunk starts one, with `build_store.jobs.step_reads`, and `ci.memory` reads it.
  - Left: a way to pin a mount that is not empty. The build of trunk reads the tenant's store and starts with a folder in its build volume, so each of its records is incomplete.
  - A CI run of flowd's prototype step runtime has a record with `step_runtime.read_records` (`fastenv exec --read-record`). Ran on the demo, no test. It misses a stat and an existence test.

## ctl

- [ ] **CI for every project that Platform starts, by a rule** (owner decision 21, no feature yet)
  - Written: flowd's `hosted_projects` rule, `forgectl-hosted-plan --flowd-parent-credential` and `--landing-workflow-file`, `flowd_platform_executor --per-project-sessions`, Platform's `project_plans.flowd` and `queue.set_landing_workflow`. Compile only, untested. Ran once on the demo.
  - Left: every test. No test shows that one project's session is refused another project.
  - Left: a command that frees the slot of an `unknown` attempt. One demo project is stuck without it.
  - Left: the adapter's repeat of a refused begin reports `execution not found`.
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
