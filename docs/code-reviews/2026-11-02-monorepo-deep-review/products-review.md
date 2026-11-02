# Product suite review

Baseline: `e9ff9464`, detached worktree `/drive2/home/lucas/tmp/superfield-worktrees/monorepo/docs-outline`. Reviewed 2 November 2026. No implementation changes.

> **First-pass record.** Severities and remedies below are the first pass. The [finding index](findings.md) and the [README](README.md) carry the verified priorities, dispositions and remediation order, graded against the canonical requirements. Where they differ, those win.

## Findings

### PROD-01 — P2: Melt UI accepts ungranted actions sharing a capability

**Location:** `melt/crates/melt-ui/src/action.rs:79–96`; related `authority.rs:125–146`, `surface.rs:109+`, `service.rs:126+`.

`execute_action` resolves the requested action, then calls `is_allowed(role, action_def.capability)`. That predicate accepts when **any** action assigned to the role carries that capability. It never checks that the requested action name is assigned. A role granted `edit_self` with `entity.save` can invoke an ungranted `edit_admin` also carrying `entity.save`, even when they name different entities. The result says `applied: true`. Surface filtering uses named grants, so the hidden action remains invocable through the service.

**Evidence:** compiled a small program against the built Melt UI library, constructing an Authority with role `editor: [edit_self]` and two ActionDefs: `edit_self` on Profile and `edit_admin` on Admin, both using `entity.save`. Asserted `!a.is_action_granted("editor", "edit_admin")`, then called `execute_action(&a, "editor", "edit_admin", None).unwrap()`. Observed:

```text
ungranted action accepted: edit_admin, applied=true
```

Existing role-scoped-surface tests pass; their denied actions use different capabilities. The current service returns an execution result rather than dispatching a database mutation; consumers trusting the successful result would authorize the wrong operation. Independent verification found an explicit Platform mitigation: `platform/src/surfaces.rs:640` checks the named grant after calling the library; preview action dispatch (`:1984`) and hosted action dispatch (`:2453`) use that guard. Its existing regression at `:2821` explicitly demonstrates the library behavior and rejects it in Platform. This is a confirmed library contract/coherence defect, reclassified P2; the reviewed Platform action paths are protected.

**Remedy:** require the named action grant as well as the capability before success. Add a regression with two actions sharing a capability and only one assigned to the caller. Confidence: high, reproduced.

### PROD-02 — P1: Blueprint redirects bypass the rule-disclosure allowlist

**Location:** `blueprint/engine/upstream.ts:123–128`; approval policy `blueprint/engine/core.ts:153–178`, startup enforcement `blueprint/engine/serve.ts:72–77`.

Startup checks the configured upstream against loopback or `approved_upstreams`, but production `OpenAIUpstream.complete` uses fetch's automatic redirect handling. A permitted endpoint returning HTTP 307/308 forwards the POST body, including grounded proprietary rule text and conversation context, to another destination without approval checks. The contract explicitly refuses unapproved upstreams because grounding carries never-disclosed rule text. This applies both to approved remote upstreams and allowed loopback upstreams; the prerequisite is a redirect response from the configured endpoint.

**Evidence:** executed the production method against two synthetic local HTTP servers. The approved source was `http://127.0.0.1:<port>/v1`; it returned 307 to `http://127.0.0.2:<port>/v1/chat/completions`. The target address was deliberately chosen because `checkUpstreamApproved` rejects it (only three named loopback hosts are accepted). It remained entirely local. The request's system prompt held only `SYNTHETIC_PRIVATE_RULE_MARKER`. The target captured its POST body and returned a minimal completion. Observed:

```text
redirect target rejected by approval check
unapproved redirect target received marker: true
```

No real rule text was sent. This establishes the redirect gap without external DNS or model behavior; an unapproved remote destination would pass through the same unguarded fetch redirect handling.

**Remedy:** refuse redirects (`redirect: "error"`) or explicitly validate every redirect destination against approval and HTTPS rules before transmitting a body. Add 307/308 and cross-origin adversarial tests. Confidence: high, reproduced.

### PROD-03 — P1: Forge exposes localhost-only knowledge pages on all interfaces

Forge is the PRD's name for the `sf-*` appliance and its `superfield` binary (`docs/prd.md`, glossary). Those crates are deprecated (engineering strategy section 3), so PROD-03, PROD-05 and PROD-06 are recorded and not fixed.

**Location:** `crates/superfield/src/main.rs:270` and `:545`; `crates/sf-serve/src/lib.rs:137–139,182–187`; `crates/sf-serve/src/routes/pages.rs:22–28,115–119,163–168`; `crates/sf-db/src/page_query.rs:123–133`.

Both `superfield serve` and the daemon default to `0.0.0.0:7000`. The page router is merged outside session middleware. Its security note and `docs/architecture.md:683` justify deferred authentication by saying the routes are localhost-only, but the listener does not enforce that restriction. A network peer able to reach the default listener can request PRD, architecture, plan and related knowledge pages without credentials.

The page query takes the latest revision by name, without a workspace argument or scoped transaction. `nexum.page_revisions` is absent from the RLS table list in `crates/sf-db/seed/schema.sql:1117+`. Exposure therefore does not depend on a database role bypassing RLS.

**Evidence:** direct CLI/daemon-to-router-to-query-and-seed trace. Existing page tests expect unauthenticated reads and use loopback test configuration; they miss actual defaults. No HTTP/database reproduction was run.

**Remedy:** enforce loopback binding for unauthenticated development mode; authenticate and workspace-scope pages when serving the network. Test actual default configuration and two workspaces. Confidence: high from source trace.

### PROD-04 — P2: Chord rejoin retains the former session subscription

**Location:** `studio/chord-server-rs/src/server.rs:256–269`, close cleanup `:164–166`, append behavior `session.rs:267–270`.

Every join appends a ClientHandle and overwrites the connection's Joined pointer, without rejecting a second join or removing old membership. Joining A then B leaves the channel subscribed to both. Closing removes only B membership. Repeated joins retain stale sessions and channels; rejoining the same session inserts duplicate connection IDs and preserves the first role found by Session::handle.

**Evidence:** booted the compiled standalone server on ephemeral loopback. Socket 1 joined A then B. Socket 2 joined A. Socket 1 still received A's state:

```text
connection now joined to b still receives state from a: true
```

The existing full WebSocket suite passes but has no repeated-join test. The bare contract deliberately accepts client asserted roles; asserting an initial role is not itself reported as an authentication flaw.

**Impact:** incorrect routing/presence, resource retention and delivery from a session other than the connection's current one. The bare development server permits arbitrary session IDs; production confidentiality severity depends on its authentication extension.

**Remedy:** reject subsequent joins or atomically detach old membership before reattaching. Test rejoin, close, duplicate IDs and concurrent final leave/join. Confidence: high, reproduced.

## Coherence and feature adequacy

| Journey/product         | Evidence inspected                                                                           | Assessment                                                                                                                                                                                                                                                                                                                    |
| ----------------------- | -------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Blueprint audit         | Evaluator, deterministic-evaluator docs, engine core/upstream/server and all Blueprint tests | Deterministic evaluation currently checks retired terms on rule catalogs and explicitly reports other rules as not evaluated. Clean output does not establish architectural compliance. A lexical grounded engine exists; a trained expert model remains a distinct research promise. PROD-02 breaks its disclosure boundary. |
| Generated UI            | Melt authority/action/surface/service/wire/HTML; Chord frame/session/server and Vamp tests   | Frozen baseline authority and contract pins agree across implementations. Named-action enforcement diverges from surface visibility in PROD-01. Publication and conformance tests do not prove accessibility/mobile browser journeys.                                                                                         |
| Forge knowledge         | Nexum ingest/query/embed; sf-db page query/seed; sf-serve pages and startup                  | Ingest serializes reingests by external key/workspace, and ordinary search carries workspace IDs. Page projection drops that context and assumes unenforced localhost access (PROD-03).                                                                                                                                       |
| Sharp changes           | README, git-backed client design, checkout, land gate and cargo_check                        | Sharp uses git objects rather than a Postgres schema. README honestly lists watch/mono land and oracle work as incomplete. Auto-detected compile gates are product policy; consumers must not treat them as runtime-test evidence. Semantic merge algorithms were not exhaustively verified.                                  |
| Wham rendering          | Spec/critique, Melt UI renderer design, HTML renderer and adapter boundary                   | Unsupported Wham shapes and HTML fallback are documented explicitly. This pass does not establish that historical critique findings remain current. Browser/iOS/IME behavior needs direct execution.                                                                                                                          |
| Appliance versus hosted | Strategy, architecture, Blueprint scope and entry points                                     | sf-* appliance storage/identity and Melt/Platform hosting are distinct by design. Historical strategy tables are not current implementation inventory; Sharp and Blueprint have evolved beyond them.                                                                                                                          |

## Leanness and maintainability

- Chord Rust/TypeScript independence is intentional and tested by `no_shared_code.rs`; collapsing it would remove independent conformance evidence, so duplication alone is not a finding.
- Melt and Chord duplicate some authority concepts but expose different abstractions: named actions versus wire-operation capabilities. PROD-01 shows why copying capability predicates across that boundary is unsafe. Establish shared adversarial authorization vectors before deciding whether to share code.
- Root architecture contains historical all-components-share-Postgres wording alongside its newer explicit Sharp-has-no-schema note. Reconcile summary sections with product designs; this is documentation maintenance rather than another runtime defect.
- No dependency was shown safely removable. Reachability, build cost and runtime profiles need investigation before recommending removals.

## Executed evidence and limits

- First `bun test ./blueprint/tests` failed because the fresh worktree lacked YAML: 5 passed, 10 module-load failures. Installed with `bun install --cwd blueprint --frozen-lockfile`, then reran: **171 passed, 0 failed**, 632 expectations.
- `CARGO_TARGET_DIR="$HOME/tmp/products-review-target" cargo test --locked -p chord-server-rs --lib`: **13 passed**. Full package run: **44 passed, 0 failed, 0 ignored**, covering unit/verdict/pin/independence/publication/WebSocket tests. Binary/doc targets had zero tests and are not counted as runtime evidence.
- Initial Melt command named nonexistent test target `authority` and ran no tests. Corrected to `cargo test --locked -p melt-ui --no-default-features --test role_scoped_surface` with the private target: **2 passed**.
- Executed synthetic upstream redirect, compiled-library action and standalone-server rejoin reproductions described above. Initial action-reproducer compilation selected incompatible serde_json artifacts; corrected by constructing typed Authority/ActionDef directly.
- Local advisory runs only; no CI-image or deployed-infrastructure evidence. No database provision, Nexum weights, browser/WASM/mobile/assistive-technology journeys, deployment recovery, full Sharp merge corpus, fuzzing, dependency vulnerability scan or trained-model evaluation.
- This is a focused boundary review across a broad suite, not exhaustive deep coverage of every Melt crate, Sharp algorithm, Nexum format or Wham widget. CCSD/FastEnv/Platform/ctl have separate reviewers. Reported passing suites do not cover the reproduced defects.

## Second pass: appliance integration and publication

### PROD-05 — P1: Appliance request handlers discard workspace transactions before querying

**Location:** `crates/sf-serve/src/routes/change.rs:49–57`, `auditor.rs:130–138`, `studio.rs:125–145,181–189`, `ingest.rs:231–244`; legacy setter `crates/sf-db/src/pool.rs:65–78`; current RLS `crates/sf-db/seed/schema.sql:1160–1190`.

Handlers check `if let Err(e) = acquire_workspace(...).await` and discard the successful returned Transaction. The transaction is dropped/rolled back before their subsequent database operation, which executes against `state.pool()` instead of that transaction. Transaction-local identity cannot propagate to that separate query. Moreover, `acquire_workspace` sets only `app.current_principal_id`, while current policies read `app.workspace_id`. Merely retaining this legacy transaction would therefore still not satisfy current policies.

**Concrete outcomes:** with a constrained RLS database role, document-list and causal/change reads cannot see even the caller's rows, and writes fail policy checks. With superuser/BYPASSRLS connections, ID-only queries such as `fetch_change` and `decision_to_requirement_chain` do not provide their own workspace filter, so a session can retrieve another workspace's known change/decision ID. Authentication itself uses unscoped pool queries, so adopting a constrained database role also requires handling session lookup deliberately. Existing test database helpers document superuser URLs (`crates/sf-db/src/testdb.rs:46–49`); successful tests through those pools do not prove request-level RLS.

**Evidence:** source traced through request handlers, SQL pool acquisition and policy definitions. No database reproduction. `GET /api/me` retains and queries its transaction correctly but tests only the legacy variable, demonstrating why that endpoint's success is insufficient evidence for other handlers.

**Expanded verification:** `project_graph.rs:300` selects one global sentinel document by title; its insert at `:316` and block/link inserts at `:349` and `:388` omit workspace IDs. Fixing the request transaction alone cannot make these writes tenant-correct: the data APIs must accept and persist workspace identity, scope the sentinel lookup, and run the entire operation in the caller transaction. The constrained-role failure claim assumes the relevant tables, grants and current RLS policies are installed; it is a source-derived outcome, not a live database reproduction.

**Remedy:** retain a transaction from `acquire_with_workspace_id` across all request queries and pass it as an executor through the data APIs, or explicitly workspace-filter APIs designed for privileged callers. Handle session lookup using its own tightly scoped authority. Test real HTTP requests under a constrained database role and under the supported privileged deployment role, with two workspaces and known foreign IDs. Confidence: high from source trace.

### PROD-06 — P1: Read-only Forge roles can reach issue creation

**Location:** `crates/sf-serve/src/routes/studio.rs:291–300`, creation handler `:110–145`; role contract `crates/sf-auth/src/context.rs:97–103`.

`POST /studio/issues` registers `post(create_issue)` without `require_write`. The handler checks the title and performs writes but never checks `ctx.role.can_write()`. Adjacent update/steer routes apply that guard, and the router's comment claims write routes reject Viewer/Auditor. Any valid Viewer/Auditor session reaches issue and child-feature insertion. This is observable mutation when the supported shared pool is privileged enough to execute the existing graph writes; a constrained role might instead encounter PROD-05, which does not implement the missing role authorization.

**Evidence:** traced outer session middleware (identity validation only), method router registration and complete creation handler. No database/HTTP reproduction. This is a distinct missing role gate, not a duplicate of workspace transaction loss.

**Remedy:** apply `require_write` to this POST method as well, preserving GET access for read-only roles. Add a role matrix covering every mutating method and assert 403 before any insert. Confidence: high from source trace.

### Additional traced coverage

- **Sharp:** followed `write-changeset` path validation before object writes (`changeset.rs:226+`, `:363+`), gitoxide scratch checkout with symlinks disabled (`gitlib.rs:993+`), landing gate subprocess timeout/group kill and scratch cleanup (`land.rs:269+`, `:365+`), target compare-and-swap retries (`land.rs:600+`), and push/tracking-ref updates (`transport.rs:141+`). These establish substantive code coverage of object creation, gates and publication boundaries. No additional defect was confirmed. Concurrent transport and semantic merge correctness remain unexecuted.
- **Nexum:** traced parse/hash/embed/write transaction, external-key advisory locking and block reuse in ingestion; workspace-filtered full-text/vector/graph search in `query.rs`; source-owned runtime signal read through sf-db into graph entity/relation writes; decision-to-requirement traversal. Ordinary search filters identity explicitly, while the auditor graph query relies on lost request RLS (PROD-05). Runtime-signal deployment-node reuse is a read-before-insert without an identified uniqueness guard; concurrent duplication needs targeted investigation before claiming idempotency. This is an open verification gap rather than another confirmed finding.
- **sf-db/sf-auth:** reviewed transaction-local versus session identity, current RLS table/policy setup, token SHA-256 storage, expiry/revocation/role parsing, federation seam (trait only), project graph sentinel writes, change reads/transitions and backup event record/query seam. Federation doc comments describe integration not present in SessionStore; no live OIDC/SAML provider is claimed. Backup-event bookkeeping alone does not prove scheduled artifact creation or restoration. No actual restore was performed.
- **Vamp publication:** traced contract-pin loading, validator/binding/vocabulary checks, in-process author/observer/unprivileged journeys, blocked-result return before writes, plain fixture-name validation and containment resolution before write (`vamp.rs:525+`). The executed publication suite covers refusal and publication. It explicitly excludes accessibility/capability-intent renderer checks; those remain a customer-release adequacy gap rather than an undisclosed implementation guarantee. No separate publication defect confirmed.

### Nexum runtime-signal concurrent insert scout (resolved: defect confirmed)

Feature `nexum-runtime-signal-concurrent-insert-scout`, run 2 November 2026 on real PostgreSQL 16 with pgvector through melt testpg. The code is `project_runtime_signal` in `crates/nexum/src/runtime_signal_projection.rs` (lookup at the `SELECT id FROM nexum.entities` step, insert at the `INSERT INTO nexum.entities` step). The earlier note named `sf-db`. That read now lives in `crates/nexum/src/runtime_signal.rs`, and the schema is `crates/nexum/seed/schema.sql`.

- **Finding:** concurrent first signals for one new deployment do create duplicate `deployment` nodes, and they split the `observed_on` relations across the duplicates. The transaction runs at READ COMMITTED, and `nexum.entities` has only its primary key and no unique index on `(workspace_id, type, deployment_id)`. No constraint holds.
- **Measurement:** `crates/nexum/tests/runtime_signal_concurrent.rs`, `concurrent_first_signals_create_duplicate_deployment_nodes`. Eight writers per round, forty rounds, each round a fresh deployment. Result: 40 of 40 rounds created duplicates (up to 5 nodes for one deployment), and 40 of 40 rounds split the relations across more than one node. No writer failed.
- **Defeat run:** `unique_index_is_the_only_thing_that_would_hold_the_count_at_one` adds a candidate partial unique index on `(workspace_id, properties ->> 'deployment_id') WHERE type = 'deployment'` in the test database only. With it the node count is exactly one in all 40 rounds, and the losing writers fail with a unique violation (157 rejected writes). The count is one only because of the index.
- **Consequence:** the doc comment's claim of one deployment per deployment per workspace is false under concurrency. A causal-chain or agent join that follows one deployment node sees only part of its signals.
- **Not decided by the scout:** the fix shape. The index alone turns the loser into an error, so the fix also needs an upsert (`INSERT ... ON CONFLICT DO NOTHING` then re-select) and a migration that merges existing duplicates. Filed as `nexum-runtime-signal-deployment-node-unique` in group `deep-review-remediation`.

The executed checks expose authorization, disclosure and session-lifecycle defects while leaving browser, database and algorithmic behavior explicitly unverified.

## Independent verification and delivery implications

Verified again at unchanged baseline `e9ff9464`. All six underlying defects remain; PROD-01 is downgraded from P1 to P2 because Platform already compensates and the library returns metadata rather than mutating application state. No new finding ID was needed; PROD-05 expands an existing root cause.

| Finding | Verification verdict                                                                                                         | Delivery consequence                                                                                                                                                       |
| ------- | ---------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| PROD-01 | Confirmed library behavior; Platform explicitly guards named actions and has a regression for this case                      | Fix centrally for Melt SDK consumers; preserve Platform guard until contract/regression alignment is proven. Do not call this a current Platform authorization bypass.     |
| PROD-02 | Confirmed configured-upstream approval plus automatic fetch redirects; no per-hop validation                                 | Block delivery of grounded Blueprint upstream service until redirects are refused or approved per hop. It is not a dependency of basic Melt runtime/Platform Git delivery. |
| PROD-03 | Confirmed both CLI and daemon defaults, public router and unscoped page SQL                                                  | Block network exposure of legacy Forge appliance; it does not describe Platform hosted ingress.                                                                            |
| PROD-04 | Confirmed repeated join overwrites only current pointer while Session appends membership; close removes only last membership | Fix before shipping collaboration on this server; sequence after core Melt/Platform execution reliability.                                                                 |
| PROD-05 | Confirmed discarded transaction, mismatched setting and pool-based SQL; expanded tenant-write omissions                      | Tenant-aware appliance data APIs and real two-workspace tests are needed; not a prerequisite to Platform's separate database model.                                        |
| PROD-06 | Confirmed missing method guard and no handler role check                                                                     | Small independent appliance fix; authorize before SQL, then verify under supported database role after PROD-05.                                                            |

The verifier reread actual call sites, router registrations, close cleanup, schema policies and data SQL. Re-executed `bun test ./blueprint/tests`: **171 passed, 0 failed, 632 expectations** (34.69 s), log `$HOME/tmp/products-verification-blueprint.log`. This rerun is separate from the original review's count; it does not add 171 distinct tests or reproduce the redirect by itself. Prior targeted reproductions remain historical evidence. No new Rust, database or browser execution was performed in this verification pass.

First-pass sequence, superseded by the [README](README.md) remediation table, which does not fix the deprecated appliance (items 5 and PROD-05) at all. Recorded as written: (1) align Melt named-action authorization and consumer regression vectors; (2) preserve Platform hosted/preview action denial in its delivery acceptance tests; (3) close Blueprint redirects when enabling grounded audits; (4) enforce Chord single-session lifecycle when enabling collaboration; (5) separately gate appliance networking and repair its tenant data path and write-role coverage. Steps 3–5 need not delay a Melt/Platform release that does not enable those products. This ordering is a review recommendation, not a planner mutation.
