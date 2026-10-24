# Workflow scheduling, engine ownership and schema evolution

## Scheduling decision

Preserve sequential shared-workspace CI as the initial protected v2 execution primitive. Add DAG fan-out as an explicit subsequent capability, included in the proposed feature-complete MVP but not a prerequisite for proving the first unattended scenario. Do not silently parallelize existing `ci.workflow` lists: later steps can depend on files created by earlier ones without declaring them.

The unit of DAG scheduling should be a job, containing a sequential list of steps with a shared private workspace and one attempt reservation. Independent jobs each get fresh workspaces and slots. `needs` connects jobs; transfer outputs through explicitly declared immutable artifact digests, not a shared writable checkout. This refines the older one-step-per-slot suggestion in `workflow.rs`: it would break ordinary build-then-test filesystem semantics if applied mechanically.

forge-flow computes ready jobs; forge-ci drives their run-only attempts; workctl composes prompt flows with those executors. flowd admits a concrete job attempt and validates its ordered steps, but does not pick the next DAG node. If busy, no hidden daemon queue is created. The driver retries with bounded backoff and holds no unused reservation while waiting for dependencies.

A DAG execution has an immutable expanded graph digest, source/policy binding and execution ID. Initially protected gates accept the existing whole sequential attempt receipts. To enable DAG gates, introduce an explicit evidence schema/policy version: bind every required job receipt to the same graph execution and approved manifest; select one successful complete attempt per job, with artifact producer digests recorded. Failed attempts remain visible. Reusing a prior job's success is forbidden unless an explicit cache/reuse policy validates all inputs. This is an intentional extension of the current no-mixing-attempts rule, not permission to splice historical step successes together.

Define dependency outcomes: failed/cancelled required jobs block dependent ordinary jobs; cleanup with `always()` can run but cannot turn the overall result green. A required skipped job fails the gate unless policy explicitly permits that skip condition. Matrix expansion is deterministic before scheduling, with stable IDs and a configured expansion cap (proposed 256 jobs). Cancellation propagates to active children and prevents new ordinary admissions; cleanup remains bounded by the execution deadline.

## Routed versus scheduled

Retain the adoption decision: one flow is routed or scheduled. A routed triage loop can be nested as a flow step in a scheduled graph. Child execution inherits stricter authority and the parent's remaining budget/deadline; nesting must not mint new resource allowances. For forgectl, transitively reject any flow whose execution reaches a prompt step. Scheduled roots with no `needs` still need an explicit mode in the new schema so an all-independent DAG cannot be mistaken for a routed flow.

Retries attach to attempts and declared step kinds. A lost RPC is recovered by request ID, not treated as a failed command. An invalid model response may use the bounded prompt retry policy; a run failure defaults to no retry. A retried job starts a new workspace and reruns its complete sequence. Resuming a routed orchestration after controller restart reads persisted outcomes and must not repeat completed effects.

## Types and evaluator ownership

Keep the current single evaluator in forge-core during the v2 migration. Moving it alone would produce dependency churn without changing semantics. When consolidating the state machine, extract a small pure `forge-flow-model` crate containing shared flow types, expression AST/evaluator and deterministic transition logic; both forge-core persistence and forge-flow parser/scheduler depend on it. forge-flow adds parsing/scheduling adapters and keeps compatibility re-exports. No reverse dependency from the model to persistence, processes, vendors or the forge.

Remove the duplicate/dead executor only after its callers and behavioral tests have moved to the canonical transition engine. A graph snapshot from `cargo tree` and a source-level boundary test should enforce the absence of process execution and vendor dependencies in the model.

## Syntax and versioning

Use the already adopted `${{ }}` expression subset. Define a small typed expression grammar and shared AST; never shell-evaluate it. Interpolation in prompts yields text. Untrusted values needed by shell commands travel as separately bound environment/argument values where possible; expression interpolation is not shell escaping. Document any explicit shell-source interpolation as code generation.

Add a workflow envelope with `format_version` and explicit execution mode. Missing version means the current legacy grammar, not 'latest'. New parser versions support the legacy form and the new grammar; a converter emits a reviewable diff and performs semantic-equivalence checks. Preserve old expression semantics when reading old documents. Unknown executable/security fields fail with a named path; an optional `extensions` namespace is inert and cannot affect execution.

Differentiate stores: plan files may remain readable with unknown data fields under the current forward-read/no-rewrite policy; executable flow definitions and signed manifests cannot ignore unknown semantics. Protocol schema, plan-file schema, workflow schema and receipt schema are independent versions. Add supported workflow versions/features to executor capabilities so dispatch can avoid unsupported nodes. A capability advertisement is a hint; final executor validation remains mandatory.

Rollout: deploy readers first, advertise supported versions, run a converter in preview mode, then commit upgraded files after eligible executors are ready. Older readers that cannot understand the envelope refuse the individual workflow; the candidate fold continues with a diagnostic. There is no way to retroactively teach an old binary a new field. Do not promise universal forward execution compatibility.

## Acceptance

Golden legacy/new parsing and conversion cases; duplicate/unknown field rejection; deterministic matrix IDs; unsupported-version skip without aborting other candidates; wrong-typed expression errors; no shell injection via bound values; nested budget exhaustion; diamond DAG with artifacts; failure and cleanup; restart between job admission and response; stale receipt/job substitution. Compare sequential build-then-test behavior before and after desugaring, including intermediate filesystem changes.

Sources: [adoption decisions](../../technical/statemachine-dsl-unification.md#decisions-at-adoption), `crates/flow/src/parse.rs`, `crates/flow/src/conditions.rs`, `crates/ci/src/workflow.rs`, [v2 attempt semantics](../../flowd-transports.md#71-authority-resolved-execution).
