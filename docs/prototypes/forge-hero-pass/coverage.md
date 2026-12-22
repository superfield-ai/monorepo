# Forge Hero Pass coverage map

Snapshot: 22 December 2026, branch `adhoc/20261222-150401-hosted-platform`, second pass on top of `756f6ef73`. The scope is section 6 of [the forge prototype plan](../forge-prototype-plan.md). The live plan was only read (`forgectl show`, `show --blocked`, `show-feature`).

This map is a review artifact. It is not a tracker, an acceptance result or a plan change. Nothing in it is tested, and nothing in it is reached by the Platform executable.

## Part A: the 37 features of section 6

These ids exist in the plan document only. `flowd-protected-install-on-hosted-platform` is the one that is filed in the plan store.

Each feature has one standing:

- **Implemented.** The library part named here does its work. It is untested and not wired. The feature is not delivered.
- **Mixed.** One part does real work. The other part refuses by name, or cannot be reached because it needs a value that no code can make.
- **Refuses.** Every call that matters returns a named refusal.
- **No code seam.** The reason is in the row.

| Product  | Implemented | Mixed | Refuses | No code seam | Total |
| -------- | ----------- | ----- | ------- | ------------ | ----- |
| Platform | 1           | 8     | 3       | 1            | 13    |
| Sharp    | 1           | 3     | 4       | 0            | 8     |
| ctl      | 0           | 6     | 2       | 2            | 10    |
| FastEnv  | 0           | 1     | 2       | 0            | 3     |
| Melt     | 0           | 1     | 2       | 0            | 3     |
| All      | 2           | 19    | 13      | 3            | 37    |

### Platform

| Feature                                  | Standing     | Seam                                                                                                                          | What it does today                                                                                                                                                                                           |
| ---------------------------------------- | ------------ | ----------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `platform-forge-strategy-record`         | No code seam | none                                                                                                                          | Omitted. Its outcome is documents only, and this pass edits no canon                                                                                                                                         |
| `platform-forge-branch-and-commit-lists` | Implemented  | `platform/src/forge/code.rs`: `CodeReader`, `GitCodeReader`, `CommitRow`, `BranchRow`                                         | Lists branches and commits of a bare repository with `git`. No route serves it                                                                                                                               |
| `platform-forge-trunk-rule`              | Mixed        | `platform/src/forge/code.rs`: `trunk_rule`, `RefMover`. Breadcrumb in `platform/src/refs.rs`                                  | The rule for a push is computed. The landing arm is unreachable. The hook does not ask the rule, so a fast-forward push to trunk still lands. Open question: who makes the first push to an empty repository |
| `platform-forge-tickets`                 | Mixed        | `platform/src/forge/tickets.rs`: `PlanStore`, `Template`, `overlaps`. `platform/src/forge/plan_client.rs`: `HostedPlanClient` | The template check, the overlaps and the HTTP client are implemented. `Unbuilt` refuses every ticket call. No adapter program exists for the client                                                          |
| `platform-forge-queue-actor-and-billing` | Refuses      | `platform/src/forge/members.rs`: `FORGE_QUEUE_ACTOR`, `QueueFiling`, `require_queue_run_billing`                              | `QueueFiling` names the actor, the entering agent and the tenant. Billing refuses                                                                                                                            |
| `platform-forge-serial-queue`            | Mixed        | `platform/src/forge/queue.rs`: `MergeQueue`, `line_through`, `filing_for`, `SharpEngine`                                      | The order, the write set and a text forecast are implemented. `compose` refuses. `land` is unreachable                                                                                                       |
| `platform-forge-questions`               | Mixed        | `platform/src/forge/queue.rs`: `Question`, `MergeQueue::park`, `MergeQueue::answer`, `CandidateForecast`                      | A forecast lists text conflicts, which Sharp may still settle. `park` and `answer` refuse                                                                                                                    |
| `platform-forge-workflow-registry`       | Mixed        | `platform/src/forge/workflows.rs`: `WorkflowDigest::of`, `RegisteredWorkflow::propose`, `WorkflowRegistry`                    | The digest and the checks on a proposed version are implemented. Register, list and read refuse                                                                                                              |
| `platform-forge-ci-lists`                | Refuses      | `platform/src/forge/ci.rs`: `CiRuns`, `RunRow`, `RunView`, `ManifestDigest`                                                   | Row shapes only. The rows live in a table this library cannot query                                                                                                                                          |
| `platform-forge-build-store`             | Mixed        | `platform/src/forge/build_cache.rs`: `job_mounts`, `StoreStats::parse`, `live_commits`, `BuildStore`, `require_storage_price` | The report parser, the hit rate and the live set are implemented. Mounts, store and price refuse. Bytes per ticket have no source                                                                            |
| `platform-forge-ci-memory`               | Mixed        | `platform/src/forge/ci_memory.rs`: `forecast`, `plan_check`, `ProtectedReuse`                                                 | A forecast for a reader is implemented. Every check reruns. A reuse is unreachable                                                                                                                           |
| `platform-forge-project-reader-role`     | Refuses      | `platform/src/forge/members.rs`: `BrowserRole::ProjectReader`, `require_project_reader`, `Command`                            | Refuses every browser read. `Command::new` refuses every browser command                                                                                                                                     |
| `platform-forge-pages`                   | Mixed        | `platform/src/forge/pages.rs`: `PAGES`, `text`, `domain_spec`, `generated`                                                    | Text drawn from supplied rows, and a Chord spec, are implemented. `generated` refuses. No route serves a page                                                                                                |

### Sharp

Every symbol is in `crates/sharp/src/forge.rs` unless the row names another file.

| Feature                                   | Standing    | Seam                                                                                  | What it does today                                                                            |
| ----------------------------------------- | ----------- | ------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------- |
| `sharp-forge-verbs-for-library-consumers` | Refuses     | `verb_in_this_build`, `FORGE_VERBS`                                                   | Names the feature flag for every verb but `symbol-selection`. The flag was not touched        |
| `sharp-forge-plain-push-merge`            | Mixed       | `write_set`, `require_plain_push_merge`                                               | The write set of a pushed commit is implemented. The merge verbs refuse                       |
| `sharp-forge-compose-candidate`           | Mixed       | `preview_candidate`, `compose_candidate`. `gitlib.rs`: `Repo::with_objects_in_memory` | A text-only preview is implemented, one tree at a time in memory. `compose_candidate` refuses |
| `sharp-forge-server-resolutions`          | Refuses     | `ResolutionStore`, `require_server_resolutions`                                       | No implementation of the trait                                                                |
| `sharp-forge-typescript-gate`             | Refuses     | `require_compile_gate`                                                                | The named refusal for the semantic merge                                                      |
| `sharp-forge-load-test`                   | Refuses     | `require_load_test`                                                                   | A measurement. It has no other code seam                                                      |
| `sharp-forge-equal-by-meaning`            | Implemented | `equal_by_meaning`, `SourceLanguage`, `Equivalence`                                   | Rust only. Every other language and every doubt is a refusal. The merge ladder is unchanged   |
| `sharp-forge-select-from-commit`          | Mixed       | `changed_sources`, `path_fallbacks`, `select_from_commit`                             | The changed files and the path reasons to rerun are implemented. The symbol walk refuses      |

### ctl

| Feature                                      | Standing     | Seam                                                                                                                                                       | What it does today                                                                                                 |
| -------------------------------------------- | ------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------ |
| `ctl-hosted-plan-adapter`                    | Mixed        | `ctl/crates/core/src/hosted_plan.rs`: `HostedPlanRequest`, `check`, `read`. `ctl/crates/ci/src/hosted_plan_adapter.rs`: `PlanService`, `answer`, `Unbuilt` | The contract, the ticket reads and the pure routing are implemented. `Unbuilt` refuses. No listener and no program |
| `ctl-shared-batch-and-queue-records`         | Refuses      | `ctl/crates/core/src/hosted_plan.rs`: `require_shared_records`                                                                                             | Records stay node-local                                                                                            |
| `ctl-serial-queue-for-hosted-plan`           | Mixed        | `ctl/crates/core/src/hosted_plan.rs`: `next_candidate`, `HostedQueueEntry`                                                                                 | The serial head of a supplied line is implemented. Batching refuses. No queue is read                              |
| `flowd-protected-install-on-hosted-platform` | No code seam | Breadcrumb in `ctl/crates/sandbox/src/protected_runner.rs`                                                                                                 | Omitted as code. It is an operator step on a dedicated host. The one feature of this list that is in the live plan |
| `flowd-workflow-registration-by-call`        | Mixed        | `ctl/crates/flowd-protocol/src/forge_host.rs`: `check_registration`, `register_workflow`                                                                   | The check of a registration against its file is implemented. Registering refuses                                   |
| `flowd-fastenv-sandbox-parity`               | No code seam | Breadcrumb in `ctl/crates/sandbox/src/backend.rs`                                                                                                          | Omitted as code. A backend already exists. The missing part is a parity proof, which needs runs                    |
| `rustc-cache-warm-from-landed-candidate`     | Mixed        | `ctl/crates/rustc-cache/src/live_refs.rs`: `BuildSource`, `may_write_store`                                                                                | The write rule of today is computed. A landed candidate is refused. The wrapper does not ask                       |
| `rustc-cache-free-by-reference`              | Mixed        | `ctl/crates/rustc-cache/src/live_refs.rs`: `stored_keys`, `sort_by_reference`, `free_by_reference`                                                         | Sorting entries by supplied uses is implemented. Freeing refuses. No build records its commit                      |
| `flowd-reuse-receipt`                        | Mixed        | `ctl/crates/flowd-protocol/src/forge_host.rs`: `ReuseReceiptPayload`, `obstacles`, `sign_reuse`, `SignedReuse`                                             | The payload and the obstacles to a reuse are implemented. Signing refuses. `SignedReuse` has no value              |
| `ctl-failed-batch-split-wired`               | Refuses      | `ctl/crates/core/src/hosted_plan.rs`: `require_wired_split`. Breadcrumb in `ctl/crates/core/src/lanes.rs`                                                  | The split exists there and has no caller                                                                           |

### FastEnv

| Feature                         | Standing | Seam                                                                      | What it does today                                 |
| ------------------------------- | -------- | ------------------------------------------------------------------------- | -------------------------------------------------- |
| `fastenv-ci-parity-with-docker` | Refuses  | `crates/fastenv/src/forge_ci.rs`: `require_ci_parity`                     | A proof, not a function                            |
| `fastenv-build-cache-volumes`   | Implemented | `crates/fastenv/src/forge_ci.rs`: `build_cache_mounts`, `warm_build_mounts`, `require_reflink`. `forge_ci/reflink.rs`: `probe` | Implemented, compile only, untested. The mounts are shaped, and one real clone on the host answers yes, no or unknown. No job has run with them |
| `fastenv-step-read-record`      | Mixed | `crates/fastenv/src/forge_ci/step_reads.rs`: `StepReadRecorder`, `ReadGap`. `forge_ci.rs`: `StepReadSet`, `step_reads` | Implemented, compile only, untested. inotify records opens under the source folder. Every record names its gaps and is incomplete, so every check runs again. `step_reads` refuses |

### Melt

| Feature                           | Standing | Seam                                                                         | What it does today                                                             |
| --------------------------------- | -------- | ---------------------------------------------------------------------------- | ------------------------------------------------------------------------------ |
| `melt-runtime-forge-jobs`         | Refuses  | `melt/crates/melt-runtime/src/forge_jobs.rs`: `plan`, `complete_step_reads`  | `plan` always holds the parity refusal                                         |
| `melt-flow-command-step-run-port` | Refuses  | `melt/crates/melt-flow/src/run_port.rs`: `CommandJobs`, `JobRunPort`         | Declines. Not installed in any engine                                          |
| `melt-ui-read-only-page-surface`  | Mixed    | `melt/crates/melt-ui/src/read_only_page.rs`: `to_domain_spec`, `render_text` | The spec and the text form are implemented. No surface renderer draws the spec |

### Parts of the plan with no feature

- **The one flow (section 4.9).** `platform/src/forge/flow.rs` and `platform/examples/forge_flow_review.rs`. Throwaway. Compiled and never run.
- **The API table (section 4.10).** `platform/src/forge/api.rs`: `OPERATIONS`. A table of names. The live catalog in `platform/src/api_catalog.rs` is unchanged.
- **The org VM tier.** `crates/fastenv/src/forge_ci.rs`: `require_single_organization` refuses two organizations. Section 6 leaves the tier out of the prototype.
- **Events.** Omitted. Agents poll, and section 9 puts an event feed out of scope.
- **Canon edits (section 7).** None was made. Each belongs to its feature.

## Part B: every open feature of the live plan

34 features were open when the plan was read again on 22 December 2026: 19 unblocked and claimed, 15 blocked. The set is the same as in the first pass. "Outside" means the owner scoped the pass to the forge plan and the feature is not part of it. It got no seam and no breadcrumb.

| Feature                                                        | Group             | Relation to this pass                                                                                                                                                                               |
| -------------------------------------------------------------- | ----------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `flowd-protected-install-on-hosted-platform`                   | customer path     | **In scope.** Breadcrumbs in `ctl/crates/sandbox/src/protected_runner.rs` and `platform/src/forge/ci.rs` (`ProtectedGreen`). No code seam: it is an operator step that waits on a dedicated CI host |
| `ci-tree-proofs-failed-only-reruns-and-closure-selection`      | consumer findings | Outside. Related in idea to 4.6 step 3. It changes this repository's own gate scripts, and "Planner only" governs that loop, not the product. No breadcrumb                                         |
| `forgectl-landing-accepts-lane-proof`                          | consumer findings | Outside. Related in idea to 4.5. It touches `ctl/crates/core/src/batches.rs`, which the candidate does not edit                                                                                     |
| `ci-run-ledger-and-waste-report`                               | consumer findings | Outside. This repository's own gate scripts                                                                                                                                                         |
| `ci-docs-lane-without-cargo-and-docs-only-refusals`            | consumer findings | Outside. Related in idea to 4.6 "Documentation". This repository's own gate scripts                                                                                                                 |
| `workctl-resume-ci-gate-under-ten-minutes`                     | consumer findings | Outside. This repository's own CI image and gate                                                                                                                                                    |
| `ci-plan-documents-and-agent-instructions`                     | consumer findings | Outside. Documents                                                                                                                                                                                  |
| `ci-select-packages-doc-edit-scope`                            | consumer findings | Outside                                                                                                                                                                                             |
| `gate-packages-caps-test-threads`                              | consumer findings | Outside                                                                                                                                                                                             |
| `ctl-release-0-26-0-ships-no-release-due`                      | consumer findings | Outside. A release                                                                                                                                                                                  |
| `fastenv-cli-own-package-no-clap-in-library`                   | ungrouped         | Outside. Same crate as `crates/fastenv/src/forge_ci.rs`. The candidate adds one `pub mod` line to `crates/fastenv/src/lib.rs`, which that feature may also edit                                     |
| `fastenv-oci-image-types-replace-oci-spec`                     | ungrouped         | Outside. Same crate, no shared file but `lib.rs`                                                                                                                                                    |
| `melt-flow-reply-names-stop-reason-and-batch-refusal`          | consumer findings | Outside. Same crate as `melt/crates/melt-flow/src/run_port.rs`. The candidate adds one `pub mod` line to `melt/crates/melt-flow/src/lib.rs`                                                         |
| `melt-data-registry-reads-many-entities-in-one-call`           | consumer findings | Outside                                                                                                                                                                                             |
| `melt-deploy-stop-keeps-dependencies-while-the-scheduler-runs` | consumer findings | Outside                                                                                                                                                                                             |
| `melt-etl-delete-imap`                                         | ungrouped         | Outside                                                                                                                                                                                             |
| `melt-inference-delete-pdf-text`                               | ungrouped         | Outside                                                                                                                                                                                             |
| `melt-new-spec-system-paths`                                   | consumer findings | Outside                                                                                                                                                                                             |
| `melt-pg-checkout-does-not-wait-on-idle-peek`                  | consumer findings | Outside                                                                                                                                                                                             |
| `melt-runbook-attest-refuses-insecure-auth-bypass`             | consumer findings | Outside                                                                                                                                                                                             |
| `melt-runbook-file-event-log-writes-whole-lines`               | consumer findings | Outside                                                                                                                                                                                             |
| `melt-schema-migration-converges-by-catalog-compare`           | consumer findings | Outside                                                                                                                                                                                             |
| `ccsd-broker-first-recheck-counts-from-window-start`           | consumer findings | Outside                                                                                                                                                                                             |
| `ccsd-audit-programs-are-library-entry-points`                 | ungrouped         | Outside                                                                                                                                                                                             |
| `ccsd-core-programs-are-library-entry-points`                  | ungrouped         | Outside                                                                                                                                                                                             |
| `ccsd-core-starts-child-roles-from-a-command`                  | ungrouped         | Outside                                                                                                                                                                                             |
| `ccsd-hardened-install-check-covers-the-melt-program`          | ungrouped         | Outside                                                                                                                                                                                             |
| `ccsd-release-artifacts-cover-the-melt-program`                | ungrouped         | Outside                                                                                                                                                                                             |
| `melt-cred-command-passes-through-to-ccsd`                     | ungrouped         | Outside                                                                                                                                                                                             |
| `melt-cred-fills-project-settings`                             | ungrouped         | Outside                                                                                                                                                                                             |
| `melt-dev-starts-ccsd-from-the-melt-program`                   | ungrouped         | Outside                                                                                                                                                                                             |
| `melt-init-host-starts-ccsd-roles`                             | ungrouped         | Outside                                                                                                                                                                                             |
| `melt-init-host-starts-ccsd-roles-as-their-own-users`          | ungrouped         | Outside                                                                                                                                                                                             |
| `melt-new-deploy-guide-uses-melt-cred`                         | ungrouped         | Outside                                                                                                                                                                                             |

One merged feature matters here: `sharp-land-gate-policy-from-trunk-and-no-build-scripts`. The first pass called it a blocker. Its fix is in the code, so it blocks nothing. The [README](README.md) names the lines.
