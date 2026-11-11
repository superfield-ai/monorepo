# Dev-scout stub map: every open plan feature

**Feature:** `scout-stub-and-annotate-open-features` (dev-scout)
**Scout date:** 2026-11-11
**Gates:** the 35 features filed from [the 11 November review](../code-reviews/20261111-2007-fable/README.md). Each depends on this scout.

This is a comment-only pass. It changes no behaviour. It marks, at the site, every place that an open feature must edit, remove or add. Each addition is stubbed as a commented signature at the place it belongs. No stub is live code.

## How to use it

Find a feature's sites with one command:

```sh
git grep -n 'SCOUT(<feature-id>)'
```

A marker is one comment line, with optional comment lines after it:

```text
SCOUT(<feature-id>) EDIT|REMOVE|ADD|TEST|DOC: <what must change here>
```

- `EDIT`: change the code below the marker.
- `REMOVE`: delete the code below the marker.
- `ADD`: new code goes here. The marker carries the proposed signature, type, route or heading.
- `TEST`: a test from the feature's test plan goes here, or this test must change. The marker carries the proposed test name.
- `DOC`: a document sentence must change.

Each feature removes its own markers when it lands. A feature is not done while `git grep 'SCOUT(<its id>)'` prints a line.

## Totals

1350 markers in 381 files, for 35 features. The line numbers below are from the scout's own commit. They drift as features land. The `git grep` command is the source of truth.

| Feature | Markers | EDIT | REMOVE | ADD | TEST | DOC | Files |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `anomaly-receiver-token-before-body` | 12 | 4 | 0 | 4 | 3 | 1 | 2 |
| `blueprint-engine-fails-closed-and-bounds-rule-disclosure` | 46 | 9 | 15 | 3 | 11 | 8 | 17 |
| `ccsd-key-store-quota-delete-and-durability` | 50 | 20 | 0 | 13 | 4 | 13 | 25 |
| `ccsd-monitor-tail-policy-signature-and-wipes` | 26 | 18 | 0 | 3 | 4 | 1 | 17 |
| `ccsd-proxy-slot-release-and-timeouts` | 19 | 15 | 1 | 1 | 2 | 0 | 2 |
| `chord-rs-schema-gate-frame-limits-and-one-contract` | 56 | 25 | 3 | 6 | 13 | 9 | 29 |
| `ci-selector-includes-working-tree-and-runtime-readers` | 23 | 7 | 0 | 9 | 2 | 5 | 13 |
| `docs-reconcile-canonical-documents-with-code` | 52 | 0 | 0 | 0 | 2 | 50 | 15 |
| `fastenv-egress-slots-survive-and-revoke` | 12 | 7 | 0 | 0 | 2 | 3 | 5 |
| `fastenv-every-release-confirms-cleanup` | 52 | 37 | 0 | 2 | 12 | 1 | 20 |
| `fastenv-one-verb-reader-for-gate-and-server` | 77 | 14 | 40 | 3 | 9 | 11 | 29 |
| `fastenv-volume-open-and-disk-limit-hardening` | 19 | 12 | 2 | 2 | 2 | 1 | 4 |
| `flowd-v2-gate-carries-session-and-drops-dead-transports` | 82 | 29 | 21 | 5 | 19 | 8 | 28 |
| `forgectl-build-output-release-path-safety` | 37 | 21 | 0 | 1 | 14 | 1 | 9 |
| `forgectl-gate-authority-not-caller-chosen` | 40 | 28 | 1 | 0 | 2 | 9 | 20 |
| `github-close-stale-issues-and-plan-issue` | 4 | 0 | 0 | 0 | 0 | 4 | 1 |
| `loop-compile-store-read-only-for-hand-runs` | 11 | 4 | 0 | 0 | 3 | 4 | 6 |
| `melt-http-bearer-auth-checks-revocation` | 45 | 12 | 10 | 1 | 14 | 8 | 15 |
| `melt-http-one-path-normalization` | 13 | 7 | 0 | 1 | 4 | 1 | 9 |
| `melt-protocol-dead-surface-removal` | 68 | 23 | 13 | 4 | 22 | 6 | 28 |
| `melt-queue-tenant-scope-scout` | 24 | 21 | 0 | 0 | 2 | 1 | 7 |
| `melt-quic-bounded-handshake-and-preauth-buffer` | 32 | 11 | 0 | 4 | 7 | 10 | 11 |
| `orphan-code-keep-or-delete-decisions` | 97 | 35 | 7 | 2 | 8 | 45 | 60 |
| `plan-refile-untracked-strategy-items` | 25 | 0 | 0 | 5 | 1 | 19 | 5 |
| `platform-anti-sybil-signals-scout` | 12 | 4 | 0 | 0 | 3 | 5 | 5 |
| `platform-backup-covers-snapshots-and-artifacts` | 21 | 13 | 0 | 0 | 2 | 6 | 7 |
| `platform-billing-fails-closed-with-reserved-admission` | 36 | 23 | 0 | 1 | 11 | 1 | 16 |
| `platform-edge-hygiene-and-dead-surface` | 84 | 29 | 18 | 0 | 33 | 4 | 31 |
| `platform-onboarding-rate-limit-and-purge` | 54 | 19 | 10 | 5 | 15 | 5 | 19 |
| `platform-recovery-key-rotation-one-transaction` | 8 | 7 | 0 | 0 | 1 | 0 | 3 |
| `platform-remove-caller-as-executor-routes` | 82 | 8 | 32 | 0 | 34 | 8 | 21 |
| `platform-request-storage-released-and-bounded` | 22 | 16 | 0 | 0 | 4 | 2 | 6 |
| `sharp-land-gate-policy-from-trunk-and-no-build-scripts` | 19 | 9 | 0 | 0 | 2 | 8 | 11 |
| `studio-token-gate-origin-and-baseline` | 60 | 28 | 0 | 5 | 18 | 9 | 24 |
| `web-reference-server-bound-chord-role` | 30 | 18 | 0 | 3 | 5 | 4 | 17 |

## What was proven, and what was not

Proven by script, over the whole diff:

- Every added line is a comment line or a blank line. No original line was changed or deleted.
- Every Rust marker is a real line comment. A lexer walked all changed Rust files and found none inside a string, a raw string or a block comment.
- `cargo fmt --all --check` passes, `cargo check --workspace --all-targets` passes, and the `fast`, `blueprint` and `docs` gates pass in the CI image. `docs` executes the Melt and web-reference tests.
- Not run: the `ci`, `ctl` and `platform` modes. Each stops at the step `container engine`, because it needs forgectl's docker proxy, and `docs/engineering-strategy.md` section 4 says `ci` cannot pass by hand. The tests those modes run were not executed. A comment cannot change a test result unless the test pins a line number or a file hash. One did, in `melt/README.md`, and the fast gate caught it. Others may exist in `ctl`, `platform` and `ccsd` tests.
- Defeat run: a copy of the diff with one changed code character fails the comment-only check.

The two check scripts were session tools and are not in the repository. The comment-only rule is simple to re-run: `git diff -U0 <scout parent> <scout commit>` must show only added comment lines.

Checked by independent auditors, one per feature, in four rounds:

| Round | Auditor behaviour | Gaps found | Repaired |
| --- | --- | --- | --- |
| 1 | Read the feature and its markers | 119 | yes |
| 2 | Shallow: under four tool calls each. Its result is not trusted. | 2 | yes |
| 3 | Had to cite a marker per criterion and open every marker site | 184 | yes |
| 4 | The same, after round 3's repairs | 198 | yes |

**The gap count did not converge.** Rounds 3 and 4 each found about 190 gaps. Most were callers and tests that a change forces to change, one step further out each round. The repairs of round 4 were not audited again.

What this means for a worker:

- The markers cover the sites that each acceptance criterion and test step names. In round 4 the auditors judged 90% of criteria (224 of 248) and test steps covered before that round's repairs.
- The markers do not promise the full blast radius. Search for callers of whatever you change.
- A comment can still break a test that pins a line number or a file hash. One did, in `melt/README.md`, and the fast gate caught it. The full `ci` gate ran before the merge for that reason.
- A marker's note is a proposal from a reading of the code. The feature's criteria win where they differ.

## Sites that carry no marker

These could not hold a comment, or the annotator chose not to place one. Each has a marker nearby where one fits.

| Feature | Path | Kind | Why |
| --- | --- | --- | --- |
| `flowd-v2-gate-carries-session-and-drops-dead-transports` | `ctl/crates/flowd-proto-grpc/proto/flowd.proto` | REMOVE | Removed by the lead: a comment in the proto file could change the generated descriptor. Delete the five unimplemented RPCs and their messages from `service Flowd`, then regenerate. |
| `plan-refile-untracked-strategy-items` | `(plan store) forgectl show reports zero open work` | EDIT | Criterion 4 is a plan-store state, not a file site. The ADD marker above 'The whole sequence below is in this repository's forgectl plan' in strategy section 5 notes it. |
| `github-close-stale-issues-and-plan-issue` | `GitHub issues and branch protection settings` | EDIT | Not a file. The owner or a repository admin acts on GitHub directly. |
| `loop-compile-store-read-only-for-hand-runs` | `AGENTS.md:36-40 (inside the sh code fence)` | EDIT | The site is inside a fenced code block with backslash continuations. The marker sits on its own line just above the fence and names the store= line and the -v "$store:$store" mount. |
| `ccsd-key-store-quota-delete-and-durability` | `docs/engineering-strategy.md` | DOC | The strategy's ccsd row (criterion 4) is outside ccsd/. Another annotator owns it. |
| `ccsd-proxy-slot-release-and-timeouts` | `ccsd/crates/core/src/proxy_ops.rs` | EDIT | Deliberately left unmarked. The criteria are met by a ProxySlot guard in proxy.rs. The review's other remedy, pruning proxy_uses of ended sessions at proxy_ops.rs:231 and db_ops.rs:155, is not required by the criteria, so marking it would be speculative. |
| `ccsd-monitor-tail-policy-signature-and-wipes` | `ccsd/docs/adr/0006-monitoring.md` | DOC | Only needed if the escaped-secret case is recorded as a known scanner limit, not fixed. The scanner/src/lib.rs marker points there. No marker was placed because the branch is conditional. |
| `fastenv-every-release-confirms-cleanup` | `crates/fastenv/src/reservations.rs` | EDIT | Replica ledger releases have no cgroup. The admission.rs release marker covers them if the type route is chosen. No marker went at those three sites. |
| `web-reference-server-bound-chord-role` | `chord/frames.md` | DOC | File is pinned by SHA-256 in chord/runtime-v1.pin.json (studio/chord is a symlink to ../chord). A comment would fail contract_pin.rs and melt-ui's pin test. The §2/§4.1 role-source DOC marker sits in chord/README.md instead, which is exempt from the pin. |
| `web-reference-server-bound-chord-role` | `studio/chord-server-rs/src/bin/chord-server.rs` | EDIT | In my paths but not marked. Its BuildOpts literal (:63) also gains the key field. The BuildOpts ADD marker in server.rs covers it implicitly. A verifier may want a separate marker. |
| `chord-rs-schema-gate-frame-limits-and-one-contract` | `chord/frames.md` | DOC | Pinned (SHA-256). These changes are described in a chord/README.md marker instead: the reference-server and byte-compat claim at lines 1-19, nav gating in §6.4/§4.4, the frame cap in §1, and the 15 MUST items in §13. |
| `chord-rs-schema-gate-frame-limits-and-one-contract` | `chord/conformance/VECTOR-FORMAT.md` | DOC | Pinned. Not edited. |
| `chord-rs-schema-gate-frame-limits-and-one-contract` | `chord/schema.json` | EDIT | JSON, and also pinned. It is the source the validator must use. |
| `chord-rs-schema-gate-frame-limits-and-one-contract` | `chord/capabilities.json` | EDIT | JSON and pinned. surface.promote is removed or defined here. Described in a chord/README.md marker. |
| `chord-rs-schema-gate-frame-limits-and-one-contract` | `chord/runtime-v1.pin.json` | EDIT | JSON. Needs new digests for new vectors and the edited frames.md. |
| `chord-rs-schema-gate-frame-limits-and-one-contract` | `studio/chord-runtime-js/schema.json` | REMOVE | JSON copy of the contract. To be generated or linked so only one copy exists. Its sync tests are marked in contract_pin.rs and capability-registry.test.ts. |
| `chord-rs-schema-gate-frame-limits-and-one-contract` | `studio/chord-runtime-js/capabilities.json` | REMOVE | JSON copy of the contract. Same as above. |
| `chord-rs-schema-gate-frame-limits-and-one-contract` | `chord/conformance/vectors/verdict/script-key.json (and extra-property, bad-prop-type, oversize-frame)` | ADD | These files do not exist yet. ADD markers are in the verdict README, chord/README.md, conformance_verdict.rs and contract_pin.rs. |
| `studio-token-gate-origin-and-baseline` | `studio/server/hub.ts` | EDIT | Not marked. The baseline loader plumbing at :110 only passes fixturesDir. The authority-freeze marker sits at session.ts, where baseline.json is read and frozen. |
| `blueprint-engine-fails-closed-and-bounds-rule-disclosure` | `blueprint/tooling/py.ts` | EDIT | Deliberately not marked. pyGlob's ENOENT->[] mirrors Python glob and is shared by many tools (Python-parity tests). The fail-closed check belongs in releaseIndex and serve.ts, which are marked. |
| `blueprint-engine-fails-closed-and-bounds-rule-disclosure` | `blueprint/engine/engine.json` | EDIT | JSON. No change needed unless the decision adds a disclosure policy field. |
| `docs-reconcile-canonical-documents-with-code` | `chord/frames.md` | DOC | Line 69 contradicts §6.4. The file is pinned, so the DOC marker is in chord/README.md. The fix also needs a re-pin of the frames.md digest. |
| `loop-compile-store-read-only-for-hand-runs` | `AGENTS.md` | EDIT | Not my path. Lines 36-40 hold the hand-run docker recipe: mount $store read-only as FORGE_RUSTC_CACHE_READ_ONLY_DIR and give the container its own writable FORGE_RUSTC_CACHE_DIR. The test step 'a write to the host store from inside the container fails' and the defeat run are recipe runs, not code. |
| `loop-compile-store-read-only-for-hand-runs` | `ctl/crates/rustc-cache/src/key.rs` | DOC | Not marked on purpose. The criterion asks only for the proc-macro key gap (key.rs:146-158) to be recorded in rustc-cache.md. That DOC marker sits before '## Budget and eviction'. |
| `ci-selector-includes-working-tree-and-runtime-readers` | `tests/ci-select-selftest.sh` | TEST | Not my path. The two selftests (an uncommitted Rust edit selects its package, a change to ctl/scripts/install-flowd.sh selects forge-flowd) and the defeat run go here. A pointer TEST marker sits at the 'package selection' step in scripts/ci-gates.sh. |
| `ci-selector-includes-working-tree-and-runtime-readers` | `AGENTS.md` | DOC | Not my path. It tells workers to run the fast gate before every commit. That may need a note once a dirty tree is reported. |
| `forgectl-gate-authority-not-caller-chosen` | `docs/engineering-strategy.md` | DOC | Not my path. The 'Capabilities' section must say the gate family is advisory on a developer host, and must say whether adopt-merged starts flowd. |
| `forgectl-gate-authority-not-caller-chosen` | `AGENTS.md` | DOC | Not my path. Under the planner-only loop it must say adopt-merged starts flowd if the round trip stays. |
| `flowd-v2-gate-carries-session-and-drops-dead-transports` | `ctl/crates/flowd-proto-grpc/proto/flowd.proto` | REMOVE | Not edited on purpose. prost-build copies proto comments, detached ones too, into the generated src/pb/*.rs that are checked in, so a marker there would change generated output on the next build. The five rpc lines (PreviewRun, GetOperation, LookupRequest, CancelOperation, RenewOperationLease) and their Request/Response messages go. Then check that OperationState and LeaseRenewal still have users. |
| `flowd-v2-gate-carries-session-and-drops-dead-transports` | `ctl/crates/flowd-proto-grpc/src/pb/flowd.v2.rs, services_client.rs, services_server.rs` | REMOVE | Generated files, regenerated from the proto by build.rs. Not edited. |
| `flowd-v2-gate-carries-session-and-drops-dead-transports` | `ctl/crates/flowd-proto-grpc/flowd.desc` | REMOVE | Binary descriptor. It must be regenerated after the proto change. |
| `flowd-v2-gate-carries-session-and-drops-dead-transports` | `ctl/crates/flowd-proto-http/ (Cargo.toml, Cargo.lock, rest of src)` | REMOVE | The whole crate is deleted. One marker sits at the top of src/lib.rs. Cargo.lock cannot carry comments. |
| `flowd-v2-gate-carries-session-and-drops-dead-transports` | `docs/engineering-strategy.md` | DOC | Not my path. The ctl row and Stage 4 item 1 must match the code. |
| `orphan-code-keep-or-delete-decisions` | `evals/` | DOC | Not my path. These are decision sites for the evals directory itself. |
| `melt-protocol-dead-surface-removal` | `melt/crates/melt-cli/templates/deploy.yaml` | EDIT | No marker: templates are copied verbatim by melt new, so a comment would change generated output. Add version: here only if the field becomes required. |
| `platform-billing-fails-closed-with-reserved-admission` | `platform/src/payments.rs (reservation table)` | ADD | A pending-reservation table is a schema change under the strategy's database migration policy; seed.rs location not marked because the table shape is the implementer's choice. Marked at payments::admit instead. |
| `melt-http-bearer-auth-checks-revocation` | `melt/crates/melt-http/src/middleware.rs` | EDIT | bearer_auth signature change is outside platform/. |
| `fastenv-volume-open-and-disk-limit-hardening` | `crates/fastenv/Cargo.toml` | ADD | The hmac crate dependency must be added. It is mentioned in the socket_grant.rs import marker. Cargo.toml was not marked in this repair pass. |
| `flowd-v2-gate-carries-session-and-drops-dead-transports` | `ctl/crates/flowd-proto-grpc/src/pb/*.rs and ctl/crates/flowd-proto-grpc/flowd.desc` | REMOVE | These are generated files and get regenerated after the five RPCs and their messages are deleted from the proto. The REMOVE marker in flowd.proto says so. |
| `docs-reconcile-canonical-documents-with-code` | `melt/README.md` | DOC | Removed by the lead: a selftest pins line 26 of this file (`melt-auth sessions`), and a marker above it shifts the line. The status paragraph says `melt-flow` remains a scaffold with no behavior. It is built. Correct that clause. |

## Markers by feature

### `anomaly-receiver-token-before-body`

| File | Lines |
| --- | --- |
| `anomaly/crates/anomaly/src/receiver.rs` | 1, 95, 105, 225, 266, 284, 306, 460, 492, 1173 |
| `anomaly/crates/anomaly/tests/otlp_receiver.rs` | 549, 552 |

### `blueprint-engine-fails-closed-and-bounds-rule-disclosure`

| File | Lines |
| --- | --- |
| `blueprint/AGENTS.md` | 37 |
| `blueprint/README.md` | 12 |
| `blueprint/docs/client-compatibility.md` | 7, 30, 34 |
| `blueprint/docs/decisions.md` | 39, 41, 43 |
| `blueprint/docs/deterministic-evaluator.md` | 13 |
| `blueprint/docs/plan.md` | 44 |
| `blueprint/docs/scope.md` | 24 |
| `blueprint/engine/anthropic.ts` | 1 |
| `blueprint/engine/client_conformance.ts` | 60, 77, 116, 150 |
| `blueprint/engine/core.ts` | 188, 206, 209 |
| `blueprint/engine/serve.ts` | 25, 37, 85, 88, 176, 209, 220 |
| `blueprint/evaluate_rules.ts` | 99, 102, 187 |
| `blueprint/tests/engine.test.ts` | 9, 57, 94, 201, 283, 373, 398, 406, 467, 490, 502, 592, 681 |
| `blueprint/tests/engine_evaluation.test.ts` | 16 |
| `blueprint/tests/evaluate_rules.test.ts` | 108 |
| `blueprint/tests/fixtures/fake-upstream.ts` | 69 |
| `platform/tests/dave.rs` | 724 |

### `ccsd-key-store-quota-delete-and-durability`

| File | Lines |
| --- | --- |
| `ccsd/README.md` | 5 |
| `ccsd/crates/core/src/bin/ccsd.rs` | 13, 95, 292, 473 |
| `ccsd/crates/core/src/daemon.rs` | 15, 107, 167, 308, 1176, 1212 |
| `ccsd/crates/core/src/keys.rs` | 15, 26, 40, 49, 66, 101 |
| `ccsd/crates/core/src/lib.rs` | 10 |
| `ccsd/crates/core/src/pg_broker_tests.rs` | 1729 |
| `ccsd/crates/core/tests/env_release_wire.rs` | 548 |
| `ccsd/crates/core/tests/fastenv_renewal.rs` | 453 |
| `ccsd/crates/core/tests/key_ops.rs` | 28, 213, 216, 218 |
| `ccsd/crates/core/tests/operator_cli.rs` | 518, 863 |
| `ccsd/crates/core/tests/pg_broker_process.rs` | 258 |
| `ccsd/crates/core/tests/proxy_transport.rs` | 210 |
| `ccsd/crates/core/tests/scram_verifier_socket.rs` | 118 |
| `ccsd/crates/core/tests/static_secret_socket.rs` | 112 |
| `ccsd/crates/protocol/src/lib.rs` | 17, 190, 273, 419, 725, 964, 1483, 2199 |
| `ccsd/docs/architecture.md` | 88 |
| `ccsd/docs/plan.md` | 3 |
| `crates/fastenv/docs/service-seam.md` | 4324 |
| `docs/engineering-strategy.md` | 35, 770 |
| `docs/technical/runtime-architecture/02-what-exists-today.md` | 34 |
| `docs/technical/runtime-architecture/07-credentials-ccsd.md` | 5 |
| `melt/crates/melt-auth/tests/password.rs` | 141 |
| `melt/crates/melt-cli/src/native_deploy/env_opt_in_tests.rs` | 632 |
| `melt/crates/melt-test/src/ccsd.rs` | 406 |
| `scripts/check-runtime-contract.sh` | 109 |

### `ccsd-monitor-tail-policy-signature-and-wipes`

| File | Lines |
| --- | --- |
| `ccsd/crates/core/src/bin/ccsd-ctl.rs` | 511 |
| `ccsd/crates/core/src/custody.rs` | 294, 334 |
| `ccsd/crates/core/src/daemon.rs` | 310, 1295 |
| `ccsd/crates/core/src/log_source.rs` | 854 |
| `ccsd/crates/core/src/monitor.rs` | 222 |
| `ccsd/crates/core/src/monitor_tests.rs` | 476 |
| `ccsd/crates/core/src/policy.rs` | 455 |
| `ccsd/crates/core/src/runtime.rs` | 1225 |
| `ccsd/crates/core/tests/daemon_runtime.rs` | 408, 920 |
| `ccsd/crates/core/tests/fastenv_token_refresh.rs` | 770 |
| `ccsd/crates/core/tests/operator_cli.rs` | 409 |
| `ccsd/crates/protocol/Cargo.toml` | 8 |
| `ccsd/crates/protocol/src/lib.rs` | 423, 966, 1433, 1495, 2157, 2432 |
| `ccsd/crates/scanner/src/lib.rs` | 445, 466 |
| `ccsd/crates/scanner/src/normalize.rs` | 113 |
| `ccsd/crates/scanner/src/tests.rs` | 176 |
| `ccsd/docs/adr/0006-monitoring.md` | 29 |

### `ccsd-proxy-slot-release-and-timeouts`

| File | Lines |
| --- | --- |
| `ccsd/crates/core/src/proxy.rs` | 616, 629, 707, 719, 733, 735, 788, 828, 846, 863, 878, 891, 896, 905, 909, 916, 932 |
| `ccsd/crates/core/tests/proxy_transport.rs` | 1000, 1003 |

### `chord-rs-schema-gate-frame-limits-and-one-contract`

| File | Lines |
| --- | --- |
| `chord/README.md` | 25, 27, 29 |
| `chord/conformance/vectors/verdict/README.md` | 24 |
| `docs/engineering-strategy.md` | 345 |
| `melt/crates/melt-ui/src/pin.rs` | 26 |
| `melt/crates/melt-ui/src/validator.rs` | 147 |
| `melt/crates/melt-ui/tests/chord_conformance.rs` | 13 |
| `melt/crates/melt-ui/tests/contract_pin.rs` | 32 |
| `platform/docs/ui-scheme.md` | 13, 104 |
| `platform/src/api_catalog.rs` | 71 |
| `platform/tests/authorized_api_catalog.rs` | 864 |
| `scripts/ci-gates.sh` | 21 |
| `studio/agent/consumer.ts` | 166, 421 |
| `studio/chord-client-js/README.md` | 20 |
| `studio/chord-client-js/runtime.js` | 66 |
| `studio/chord-runtime-js/registry.js` | 76 |
| `studio/chord-runtime-js/store.js` | 329 |
| `studio/chord-server-rs/Cargo.toml` | 23 |
| `studio/chord-server-rs/README.md` | 36, 86 |
| `studio/chord-server-rs/src/lib.rs` | 126, 130, 278 |
| `studio/chord-server-rs/src/path_contain.rs` | 20 |
| `studio/chord-server-rs/src/server.rs` | 52, 82, 131, 140, 156, 191 |
| `studio/chord-server-rs/src/session.rs` | 115, 156, 282, 337, 339, 382, 603, 636 |
| `studio/chord-server-rs/src/vamp.rs` | 63, 77, 154, 344, 454 |
| `studio/chord-server-rs/tests/conformance_verdict.rs` | 24, 118 |
| `studio/chord-server-rs/tests/contract_pin.rs` | 14, 98 |
| `studio/chord-server-rs/tests/ws_conformance.rs` | 215, 283 |
| `studio/server/index.ts` | 311 |
| `studio/server/session.ts` | 343, 377 |
| `studio/test/capability-registry.test.ts` | 308 |

### `ci-selector-includes-working-tree-and-runtime-readers`

| File | Lines |
| --- | --- |
| `ci/affected-packages.py` | 2, 178, 207, 231, 251, 567 |
| `ci/select-packages.sh` | 9, 132, 147 |
| `crates/contextctl/Cargo.toml` | 25 |
| `crates/sharp/tests/symbol_selection.rs` | 279 |
| `ctl/crates/ci/Cargo.toml` | 7 |
| `ctl/crates/flowd/Cargo.toml` | 15 |
| `ctl/crates/sandbox/Cargo.toml` | 7 |
| `ctl/crates/uds/Cargo.toml` | 12 |
| `ctl/workctl/Cargo.toml` | 11 |
| `docs/engineering-strategy.md` | 460 |
| `platform/Cargo.toml` | 13 |
| `scripts/ci-gates.sh` | 570, 696, 724 |
| `tests/ci-select-selftest.sh` | 8, 94 |

### `docs-reconcile-canonical-documents-with-code`

| File | Lines |
| --- | --- |
| `.agents/agent-warnings.md` | 10, 37 |
| `README.md` | 3, 33, 39, 45, 87 |
| `ccsd/docs/plan.md` | 19 |
| `chord/README.md` | 31 |
| `docs/adr-ci-execution-manifest.md` | 5, 8, 16, 110, 139 |
| `docs/architecture.md` | 29 |
| `docs/engineering-strategy.md` | 25, 31, 33, 58, 66, 129, 192, 219, 292, 571, 806, 823, 869, 898 |
| `docs/prd.md` | 3, 15, 75, 208 |
| `docs/tracker-sync-design.md` | 11, 46, 60, 223 |
| `melt/crates/melt-ui/tests/contract_pin.rs` | 34 |
| `platform/docs/architecture.md` | 604 |
| `platform/docs/billing.md` | 35, 88, 97 |
| `platform/docs/onboarding.md` | 17, 75, 88, 94, 111, 135, 176 |
| `platform/docs/prd.md` | 27, 68 |
| `scripts/check-doc-conformance.sh` | 72 |

### `fastenv-egress-slots-survive-and-revoke`

| File | Lines |
| --- | --- |
| `crates/fastenv/docs/service-seam.md` | 3097, 3906 |
| `crates/fastenv/src/relay.rs` | 117, 1319, 1345, 1382, 2467, 2739, 2833 |
| `crates/fastenv/src/tighten_planes.rs` | 103 |
| `crates/fastenv/tests/network_relay.rs` | 1660 |
| `crates/fastenv/tests/policy_tightening_planes.rs` | 205 |

### `fastenv-every-release-confirms-cleanup`

| File | Lines |
| --- | --- |
| `crates/fastenv/docs/service-seam.md` | 3657 |
| `crates/fastenv/src/agent_wire.rs` | 222, 472 |
| `crates/fastenv/src/docker/mod.rs` | 704 |
| `crates/fastenv/src/launcher/barrier.rs` | 426, 963 |
| `crates/fastenv/src/launcher/ns_hold.rs` | 427 |
| `crates/fastenv/src/log_pipeline.rs` | 1490, 1549, 1817 |
| `crates/fastenv/src/quota/admission.rs` | 834 |
| `crates/fastenv/src/quota/volume.rs` | 480, 742 |
| `crates/fastenv/src/recovery.rs` | 137 |
| `crates/fastenv/src/relay.rs` | 2021, 3133, 3226 |
| `crates/fastenv/src/reservations.rs` | 1104, 1230, 1316 |
| `crates/fastenv/src/wire_server.rs` | 587, 2211, 2426, 2436, 2559, 2569, 2701, 2718, 2794, 3104, 3169, 3376, 3385, 3431, 3453, 4638, 4729, 5063, 5116 |
| `crates/fastenv/src/wire_streams.rs` | 321 |
| `crates/fastenv/tests/grant_host.rs` | 1436 |
| `crates/fastenv/tests/network_relay.rs` | 520 |
| `crates/fastenv/tests/runtime_admission.rs` | 305, 357, 420 |
| `crates/fastenv/tests/support/agent_rig.rs` | 169 |
| `crates/fastenv/tests/wire_agent_job.rs` | 98, 169, 535 |
| `crates/fastenv/tests/wire_lifecycle.rs` | 446, 1247 |
| `crates/fastenv/tests/wire_streams.rs` | 335 |

### `fastenv-one-verb-reader-for-gate-and-server`

| File | Lines |
| --- | --- |
| `crates/fastenv/docs/service-seam.md` | 56, 305, 422, 497, 509, 540, 1151, 1875, 1970 |
| `crates/fastenv/src/conformance/cases.rs` | 1169 |
| `crates/fastenv/src/conformance/cases_identity.rs` | 531, 623 |
| `crates/fastenv/src/main.rs` | 107, 428, 473 |
| `crates/fastenv/src/service.rs` | 411, 462 |
| `crates/fastenv/src/socket_grant.rs` | 69, 161, 188, 257, 989, 1036, 1043, 1047, 1050, 1052, 1063, 1070, 1074, 1088, 1094, 1106, 1119, 1324, 1335, 1509, 1553, 1566, 1698, 1859, 1877, 1892, 1968, 2020 |
| `crates/fastenv/src/wire_server.rs` | 1342, 1405 |
| `crates/fastenv/src/wire_streams.rs` | 177, 1353 |
| `crates/fastenv/tests/controller_reservations.rs` | 129 |
| `crates/fastenv/tests/grant_host.rs` | 1899 |
| `crates/fastenv/tests/native_conformance.rs` | 774 |
| `crates/fastenv/tests/network_relay.rs` | 839 |
| `crates/fastenv/tests/registry_live_source.rs` | 608, 623 |
| `crates/fastenv/tests/runtime_watchdog.rs` | 126 |
| `crates/fastenv/tests/socket_grant.rs` | 237, 267, 400, 407, 807 |
| `crates/fastenv/tests/support/agent_rig.rs` | 309 |
| `crates/fastenv/tests/throwaway_watchdog.rs` | 141 |
| `crates/fastenv/tests/watcher_token.rs` | 253 |
| `crates/fastenv/tests/wire_agent.rs` | 116 |
| `crates/fastenv/tests/wire_agent_volumes.rs` | 70 |
| `crates/fastenv/tests/wire_connection_lifetime.rs` | 138 |
| `crates/fastenv/tests/wire_exec.rs` | 111 |
| `crates/fastenv/tests/wire_lifecycle.rs` | 116, 647 |
| `crates/fastenv/tests/wire_nesting.rs` | 649, 1575 |
| `crates/fastenv/tests/wire_replace.rs` | 93 |
| `crates/fastenv/tests/wire_streams.rs` | 139 |
| `melt/crates/melt-cli/src/native_deploy/env_opt_in_tests.rs` | 434 |
| `melt/crates/melt-cli/tests/native_snapshot_real.rs` | 266 |
| `melt/crates/melt-cli/tests/native_typical_real.rs` | 207 |

### `fastenv-volume-open-and-disk-limit-hardening`

| File | Lines |
| --- | --- |
| `crates/fastenv/src/agent_volume_wire.rs` | 76, 381, 404, 424, 457, 495, 516, 625, 710, 765, 1360 |
| `crates/fastenv/src/du.rs` | 271 |
| `crates/fastenv/src/exec.rs` | 572, 1034 |
| `crates/fastenv/src/socket_grant.rs` | 30, 100, 126, 725, 869 |

### `flowd-v2-gate-carries-session-and-drops-dead-transports`

| File | Lines |
| --- | --- |
| `Cargo.toml` | 32, 66 |
| `ctl/crates/core/src/bound.rs` | 225, 595 |
| `ctl/crates/flowd-authority/src/durable.rs` | 487, 619, 681 |
| `ctl/crates/flowd-authority/src/durable/sessions.rs` | 112, 202, 427, 442, 516, 705 |
| `ctl/crates/flowd-authority/src/durable/types.rs` | 180, 289 |
| `ctl/crates/flowd-authority/tests/admission_crash_boundary.rs` | 164 |
| `ctl/crates/flowd-client/src/lib.rs` | 54, 69, 126, 151, 173, 181, 222, 714, 807, 826, 899, 918 |
| `ctl/crates/flowd-client/tests/carrier_auth_tests.rs` | 306 |
| `ctl/crates/flowd-client/tests/client_migration_tests.rs` | 220, 287, 436 |
| `ctl/crates/flowd-client/tests/durable_operations_tests.rs` | 255, 354, 601, 707 |
| `ctl/crates/flowd-proto-grpc/src/lib.rs` | 34, 929, 951, 1030, 1063, 1080, 1099, 1244 |
| `ctl/crates/flowd-proto-grpc/src/session.rs` | 83, 103, 208 |
| `ctl/crates/flowd-proto-grpc/tests/context_service_compat.rs` | 35 |
| `ctl/crates/flowd-proto-grpc/tests/gate_action_release_tag.rs` | 34 |
| `ctl/crates/flowd-proto-grpc/tests/gate_action_unknown_refused.rs` | 42, 49 |
| `ctl/crates/flowd-proto-http/src/lib.rs` | 1 |
| `ctl/crates/flowd-protocol/src/lib.rs` | 1419, 1426, 1501 |
| `ctl/crates/flowd/src/gate.rs` | 64, 849, 864, 942, 957, 968, 988, 999, 1018, 1033, 1042 |
| `ctl/crates/flowd/src/gate/tests.rs` | 919 |
| `ctl/crates/flowd/src/ledger.rs` | 218, 504, 536, 564 |
| `ctl/crates/flowd/tests/protected_install_support/mod.rs` | 1343 |
| `ctl/docs/flowd-transports-comparison.md` | 137 |
| `ctl/docs/flowd-transports.md` | 918, 1510 |
| `ctl/docs/technical/daemon.md` | 332 |
| `ctl/scripts/carrier_benchmark.sh` | 12 |
| `ctl/scripts/gen_test_certs.sh` | 53 |
| `ctl/tests/flowd_v2_conformance.rs` | 32 |
| `docs/engineering-strategy.md` | 37, 100, 800 |

### `forgectl-build-output-release-path-safety`

| File | Lines |
| --- | --- |
| `ci/Dockerfile` | 80 |
| `ctl/crates/core/src/build_output.rs` | 54, 92, 101, 107, 156, 185, 241 |
| `ctl/crates/core/src/build_output_tests.rs` | 3, 38, 58, 73, 93, 108, 122, 139, 154, 160 |
| `ctl/crates/core/src/claim_owner.rs` | 45, 84, 112, 138, 186, 197, 219, 279, 317, 363 |
| `ctl/src/cmd/build_output.rs` | 50, 94, 140, 181 |
| `ctl/src/cmd/feature.rs` | 724, 847 |
| `ctl/src/cmd/workflow.rs` | 764 |
| `ctl/src/fragments/ci_support.rs` | 478 |
| `ctl/tests/cli_dispatch.rs` | 251 |

### `forgectl-gate-authority-not-caller-chosen`

| File | Lines |
| --- | --- |
| `AGENTS.md` | 15, 51 |
| `ctl/crates/core/src/config.rs` | 218, 1085 |
| `ctl/crates/core/src/config_layers.rs` | 348 |
| `ctl/crates/flowd/src/gate.rs` | 147 |
| `ctl/docs/architecture.md` | 557, 566, 569 |
| `ctl/docs/technical/daemon.md` | 1244 |
| `ctl/src/cmd/completion.rs` | 1280, 1349 |
| `ctl/src/cmd/feature.rs` | 205 |
| `ctl/src/fragments/capabilities.rs` | 93 |
| `ctl/src/fragments/gate.rs` | 1, 195, 208, 253, 294, 455, 499 |
| `ctl/src/fragments/runtime.rs` | 201, 483 |
| `ctl/tests/adopt_merged_command.rs` | 12, 97, 197 |
| `ctl/tests/config_layering.rs` | 158 |
| `ctl/tests/dirty_worktree_kept.rs` | 103 |
| `ctl/tests/external_dependency_merge_gate.rs` | 98 |
| `ctl/tests/flowd_v2_retire_uid_authority.rs` | 574 |
| `ctl/tests/gate_authority.rs` | 107, 288, 333, 401, 434 |
| `ctl/tests/plan_archive.rs` | 146 |
| `ctl/tests/shell_commands.rs` | 488, 588 |
| `docs/engineering-strategy.md` | 265, 585 |

### `github-close-stale-issues-and-plan-issue`

| File | Lines |
| --- | --- |
| `docs/engineering-strategy.md` | 68, 104, 561, 877 |

### `loop-compile-store-read-only-for-hand-runs`

| File | Lines |
| --- | --- |
| `AGENTS.md` | 33, 35 |
| `ctl/crates/rustc-cache/src/run.rs` | 327, 516 |
| `ctl/crates/rustc-cache/src/store.rs` | 153, 309 |
| `ctl/crates/rustc-cache/tests/shared_host_store.rs` | 434 |
| `ctl/docs/technical/rustc-cache.md` | 94, 322, 353 |
| `docs/engineering-strategy.md` | 650 |

### `melt-http-bearer-auth-checks-revocation`

| File | Lines |
| --- | --- |
| `melt/crates/melt-http/src/cookie.rs` | 1, 96 |
| `melt/crates/melt-http/src/lib.rs` | 40, 99, 108, 119 |
| `melt/crates/melt-http/src/middleware.rs` | 15, 210, 225 |
| `melt/crates/melt-http/src/router.rs` | 21, 38, 110, 132, 142, 153, 176, 194, 241, 249, 286, 293 |
| `melt/crates/melt-http/tests/client.rs` | 184 |
| `melt/crates/melt-http/tests/http.rs` | 176, 207, 242, 481 |
| `melt/crates/melt-http/tests/refusal_bodies.rs` | 12, 86, 98, 118 |
| `melt/crates/melt-http/tests/telemetry.rs` | 32, 79 |
| `melt/docs/design/http.md` | 66, 70, 78, 179 |
| `platform/README.md` | 13 |
| `platform/src/api_catalog.rs` | 981 |
| `platform/src/edge.rs` | 131, 146, 170, 2236 |
| `platform/src/main.rs` | 524 |
| `platform/src/seed.rs` | 308 |
| `platform/tests/auth.rs` | 241 |

### `melt-http-one-path-normalization`

| File | Lines |
| --- | --- |
| `melt/crates/melt-http/src/lib.rs` | 143 |
| `melt/crates/melt-http/src/middleware.rs` | 162, 337 |
| `melt/crates/melt-http/src/router.rs` | 67, 190, 303 |
| `melt/crates/melt-http/src/server.rs` | 340 |
| `melt/crates/melt-http/tests/session_restricted.rs` | 298 |
| `melt/docs/design/http.md` | 21 |
| `platform/src/edge.rs` | 149, 1653 |
| `platform/tests/auth.rs` | 110 |
| `platform/tests/discovery.rs` | 175 |

### `melt-protocol-dead-surface-removal`

| File | Lines |
| --- | --- |
| `melt/crates/melt-cli/src/deploy.rs` | 1574, 3246, 3259 |
| `melt/crates/melt-flow/Cargo.toml` | 50 |
| `melt/crates/melt-flow/src/host.rs` | 106, 136, 144, 151, 162, 245 |
| `melt/crates/melt-flow/src/log_store.rs` | 39 |
| `melt/crates/melt-flow/src/prompt_port.rs` | 50, 73, 86, 194, 220, 359, 374, 386, 416 |
| `melt/crates/melt-flow/tests/host_flow.rs` | 346 |
| `melt/crates/melt-flow/tests/multi_batch.rs` | 112, 589 |
| `melt/crates/melt-http/src/middleware.rs` | 103 |
| `melt/crates/melt-inference/src/span.rs` | 53 |
| `melt/crates/melt-queue/Cargo.toml` | 18 |
| `melt/crates/melt-queue/src/api.rs` | 425, 594, 679, 698, 764, 820, 1143, 1778, 2013 |
| `melt/crates/melt-queue/tests/app_ops.rs` | 306, 385, 417, 469 |
| `melt/crates/melt-queue/tests/payload_handoff.rs` | 440, 798 |
| `melt/crates/melt-quic/src/frame.rs` | 5, 45, 107, 124, 152, 162, 168, 226, 236 |
| `melt/crates/melt-quic/src/lib.rs` | 45 |
| `melt/crates/melt-ui/src/action.rs` | 79 |
| `melt/crates/melt-ui/src/lib.rs` | 172 |
| `melt/crates/melt-ui/tests/role_scoped_surface.rs` | 185 |
| `melt/crates/melt-worker/Cargo.toml` | 23 |
| `melt/crates/melt-worker/src/transport.rs` | 218 |
| `melt/crates/melt-worker/tests/payload_read.rs` | 551 |
| `melt/crates/melt-worker/tests/telemetry_export.rs` | 464, 745 |
| `melt/crates/melt-worker/tests/transport.rs` | 644, 663, 779, 1820 |
| `melt/docs/decisions.md` | 7 |
| `melt/docs/deps.md` | 94 |
| `melt/docs/design/deploy.md` | 25 |
| `melt/docs/design/flow.md` | 43 |
| `melt/docs/design/scheduler.md` | 331 |

### `melt-queue-tenant-scope-scout`

| File | Lines |
| --- | --- |
| `melt/crates/melt-queue/src/api.rs` | 576, 1168, 1181, 1204, 1246, 1469 |
| `melt/crates/melt-queue/src/lib.rs` | 39, 289, 450, 537, 628, 932 |
| `melt/crates/melt-queue/src/registry.rs` | 16, 168, 336, 362, 392, 417 |
| `melt/crates/melt-queue/src/views.rs` | 35, 119 |
| `melt/crates/melt-queue/tests/queue.rs` | 864 |
| `melt/crates/melt-worker/tests/transport.rs` | 482, 693 |
| `melt/docs/design/scheduler.md` | 211 |

### `melt-quic-bounded-handshake-and-preauth-buffer`

| File | Lines |
| --- | --- |
| `melt/crates/melt-cli/src/scheduler_wiring.rs` | 2901, 3097, 3119 |
| `melt/crates/melt-queue/src/api.rs` | 556, 1342, 2223 |
| `melt/crates/melt-quic/src/blocking.rs` | 479, 489, 583, 612, 617, 642, 747 |
| `melt/crates/melt-quic/src/lib.rs` | 50 |
| `melt/crates/melt-quic/src/server.rs` | 19, 43, 48, 56, 67 |
| `melt/crates/melt-quic/tests/quic.rs` | 294, 297 |
| `melt/crates/melt-worker/tests/transport.rs` | 595, 712 |
| `melt/docs/decisions.md` | 185 |
| `melt/docs/design/deploy.md` | 533 |
| `melt/docs/design/scheduler.md` | 202, 218, 223, 300, 335, 352 |
| `melt/docs/design/telemetry.md` | 64 |

### `orphan-code-keep-or-delete-decisions`

| File | Lines |
| --- | --- |
| `.agents/agent-ensure-feature.md` | 294 |
| `Cargo.toml` | 5, 15, 19, 80, 116 |
| `README.md` | 17 |
| `ci/Dockerfile` | 182 |
| `ci/select-packages.sh` | 36, 156, 179 |
| `ci/wasm-toolchain-selftest.sh` | 25 |
| `crates/fastenv/src/lib.rs` | 10 |
| `crates/fastenv/src/main.rs` | 9, 17 |
| `crates/fastenv/src/quota.rs` | 44 |
| `crates/fastenv/src/service.rs` | 32, 36 |
| `crates/fastenv/src/telemetry.rs` | 31 |
| `crates/nexum/src/lib.rs` | 1 |
| `crates/nexum/src/query.rs` | 557, 624 |
| `crates/nexum/tests/integration.rs` | 334 |
| `crates/sharp/README.md` | 13 |
| `docs/architecture.md` | 35 |
| `docs/engineering-strategy.md` | 41, 131, 194, 341, 370, 555, 599, 874, 875 |
| `docs/eval-design.md` | 126, 176 |
| `evals/README.md` | 3 |
| `melt/crates/melt-cli/Cargo.toml` | 44 |
| `melt/crates/melt-cli/src/deploy/backup.rs` | 29 |
| `melt/crates/melt-cli/src/deploy/backup/tests.rs` | 599 |
| `melt/crates/melt-cli/src/native_deploy.rs` | 1160 |
| `melt/crates/melt-cli/src/replica_credentials.rs` | 30 |
| `melt/crates/melt-cli/src/runbook_run.rs` | 19 |
| `melt/crates/melt-cli/src/scheduler_real_recovery.rs` | 43 |
| `melt/crates/melt-cli/src/scheduler_wiring.rs` | 43 |
| `melt/crates/melt-etl/Cargo.toml` | 1 |
| `melt/crates/melt-flow/Cargo.toml` | 1, 18 |
| `melt/crates/melt-flow/src/host.rs` | 27, 29 |
| `melt/crates/melt-flow/src/log_store.rs` | 11 |
| `melt/crates/melt-flow/src/prompt_port.rs` | 60 |
| `melt/crates/melt-flow/tests/host_flow.rs` | 28 |
| `melt/crates/melt-flow/tests/multi_batch.rs` | 23 |
| `melt/crates/melt-inference/Cargo.toml` | 1 |
| `melt/crates/melt-runbook/Cargo.toml` | 16 |
| `melt/crates/melt-runbook/src/engine.rs` | 16 |
| `melt/crates/melt-telemetry/Cargo.toml` | 31 |
| `melt/crates/melt-ui/Cargo.toml` | 24 |
| `melt/crates/melt-worker/Cargo.toml` | 1 |
| `melt/examples/web-reference/Cargo.toml` | 27 |
| `melt/examples/wham-demo/Cargo.toml` | 1 |
| `scripts/check-db-test-harness.py` | 24 |
| `scripts/check-doc-conformance.sh` | 26, 56, 140 |
| `scripts/check-doc-prettier.sh` | 16, 47 |
| `scripts/check-melt-inference-deps.sh` | 2 |
| `scripts/check-melt-worker-deps.sh` | 2 |
| `scripts/ci-gates.sh` | 29, 40, 46, 234, 319, 442, 473, 480, 669, 676 |
| `scripts/eval-tier2-nightly-aggregate.py` | 2 |
| `scripts/eval-tier2-nightly-gate.sh` | 2 |
| `scripts/fetch-embed-weights.sh` | 2 |
| `scripts/product-deps.toml` | 33, 55, 78, 82, 86 |
| `studio/README.md` | 3 |
| `tests/coverage-truth-selftest.sh` | 85 |
| `tests/doc-conformance-selftest.sh` | 22 |
| `tests/doc-prettier-coverage-selftest.sh` | 37, 72 |
| `tests/eval-tier2-nightly-gate-selftest.sh` | 2 |
| `tests/melt-inference-deps-selftest.sh` | 2 |
| `tests/melt-worker-deps-selftest.sh` | 2 |
| `wham/README.md` | 3 |

### `plan-refile-untracked-strategy-items`

| File | Lines |
| --- | --- |
| `ccsd/docs/plan.md` | 23 |
| `docs/engineering-strategy.md` | 39, 221, 235, 276, 294, 471, 553, 563, 595, 601, 742, 785, 792, 802, 812, 827, 831, 900 |
| `platform/docs/architecture.md` | 300, 329, 375, 606 |
| `platform/docs/billing.md` | 86 |
| `platform/src/payments.rs` | 1171 |

### `platform-anti-sybil-signals-scout`

| File | Lines |
| --- | --- |
| `platform/docs/billing.md` | 33, 47 |
| `platform/src/credit.rs` | 1, 200, 230, 302, 399, 453, 1196 |
| `platform/src/edge.rs` | 671 |
| `platform/tests/credit_eligibility.rs` | 139 |
| `platform/tests/sf_eligibility.rs` | 110 |

### `platform-backup-covers-snapshots-and-artifacts`

| File | Lines |
| --- | --- |
| `platform/README.md` | 18 |
| `platform/docs/architecture.md` | 206, 210, 214, 218 |
| `platform/src/backup.rs` | 3, 59, 217, 344, 368, 397, 471, 578 |
| `platform/src/main.rs` | 108 |
| `platform/src/requests.rs` | 3001 |
| `platform/tests/common/acceptance/restore.rs` | 20, 66, 80, 171 |
| `platform/tests/git_backup.rs` | 317, 341 |

### `platform-billing-fails-closed-with-reserved-admission`

| File | Lines |
| --- | --- |
| `platform/docs/billing.md` | 94 |
| `platform/src/cancellation.rs` | 180, 199, 276, 489 |
| `platform/src/dave.rs` | 1375, 1383, 1391, 1411, 1502 |
| `platform/src/defeat.rs` | 34, 132 |
| `platform/src/dispatch.rs` | 316, 423, 784 |
| `platform/src/payments.rs` | 73, 374, 422, 741, 1023 |
| `platform/src/requests.rs` | 1442, 1516, 1541, 1606, 1813, 2688 |
| `platform/tests/authorized_api_catalog.rs` | 82 |
| `platform/tests/billable_service_admission.rs` | 398, 592 |
| `platform/tests/blueprint_audit.rs` | 125 |
| `platform/tests/dave.rs` | 335 |
| `platform/tests/defeat_hooks.rs` | 39 |
| `platform/tests/eula_training_provenance.rs` | 106 |
| `platform/tests/projects_service_enablement.rs` | 99 |
| `platform/tests/reviewed_audit_dataset.rs` | 177 |
| `platform/tests/service_requests.rs` | 106 |

### `platform-edge-hygiene-and-dead-surface`

| File | Lines |
| --- | --- |
| `platform/docs/architecture.md` | 67, 465 |
| `platform/docs/onboarding.md` | 86 |
| `platform/docs/prd.md` | 116 |
| `platform/src/billing.rs` | 693, 1227 |
| `platform/src/bin/sf/main.rs` | 712 |
| `platform/src/claims.rs` | 413, 559, 702, 813, 890, 1043 |
| `platform/src/edge.rs` | 345, 356, 359, 473, 491, 532, 537, 564, 1291, 1342 |
| `platform/src/live_traffic.rs` | 130 |
| `platform/src/payments.rs` | 399, 733 |
| `platform/src/projects.rs` | 56, 66, 77, 146, 186, 227, 307, 378, 585, 670 |
| `platform/src/registry.rs` | 152, 316, 833, 903, 1017 |
| `platform/src/requests.rs` | 847 |
| `platform/src/seed.rs` | 133 |
| `platform/src/telemetry.rs` | 303 |
| `platform/src/wire.rs` | 303, 358 |
| `platform/src/worker.rs` | 105, 108, 262, 511, 648, 1048 |
| `platform/tests/agent_enrollment.rs` | 649, 936 |
| `platform/tests/billable_service_admission.rs` | 312 |
| `platform/tests/blueprint_audit.rs` | 405 |
| `platform/tests/ci_runs.rs` | 427 |
| `platform/tests/claims.rs` | 371, 373 |
| `platform/tests/deploy_requests.rs` | 560, 2109 |
| `platform/tests/eula_training_provenance.rs` | 293 |
| `platform/tests/key_loss_recovery.rs` | 712, 1148 |
| `platform/tests/projects_service_enablement.rs` | 259, 263, 504, 578, 652 |
| `platform/tests/protected_refs.rs` | 411 |
| `platform/tests/recovery_keys.rs` | 629, 667, 1057, 1089, 1197, 1213 |
| `platform/tests/reviewed_audit_dataset.rs` | 376 |
| `platform/tests/service_requests.rs` | 363, 1144, 1208, 1223 |
| `platform/tests/task_requests.rs` | 504 |
| `platform/tests/vision_acceptance.rs` | 611, 1104 |

### `platform-onboarding-rate-limit-and-purge`

| File | Lines |
| --- | --- |
| `melt/crates/melt-http/src/middleware.rs` | 247 |
| `platform/docs/architecture.md` | 117 |
| `platform/docs/onboarding.md` | 54, 81, 93 |
| `platform/docs/ui-scheme.md` | 57 |
| `platform/src/api_catalog.rs` | 548, 682 |
| `platform/src/bin/sf/main.rs` | 699, 709, 715, 1458 |
| `platform/src/claims.rs` | 82, 199, 262, 529, 595, 648, 709, 930, 1004 |
| `platform/src/edge.rs` | 153, 223, 351, 406, 1056, 1152, 1200, 1246, 1284, 1357 |
| `platform/src/main.rs` | 273, 366, 542 |
| `platform/src/quota.rs` | 119 |
| `platform/src/registry.rs` | 210, 707 |
| `platform/src/wire.rs` | 237 |
| `platform/src/worker.rs` | 126 |
| `platform/tests/agent_enrollment.rs` | 602, 676 |
| `platform/tests/authorized_api_catalog.rs` | 713 |
| `platform/tests/claims.rs` | 333, 485 |
| `platform/tests/cli.rs` | 681 |
| `platform/tests/key_loss_recovery.rs` | 813, 835, 842, 924, 1196 |
| `platform/tests/recovery_keys.rs` | 339, 586, 970, 1074 |

### `platform-recovery-key-rotation-one-transaction`

| File | Lines |
| --- | --- |
| `platform/src/claims.rs` | 738, 888, 1175, 1205 |
| `platform/src/registry.rs` | 829, 1030, 1098 |
| `platform/tests/recovery_keys.rs` | 898 |

### `platform-remove-caller-as-executor-routes`

| File | Lines |
| --- | --- |
| `platform/docs/architecture.md` | 234, 251, 270, 287, 295, 325 |
| `platform/docs/onboarding.md` | 215 |
| `platform/docs/prd.md` | 69 |
| `platform/src/blueprint.rs` | 413 |
| `platform/src/cancellation.rs` | 15 |
| `platform/src/ci_runs.rs` | 24, 481 |
| `platform/src/defeat.rs` | 27, 37, 61, 135, 138 |
| `platform/src/dispatch.rs` | 396, 413, 733 |
| `platform/src/edge.rs` | 341, 456, 461, 468, 472, 478, 508, 512 |
| `platform/src/requests.rs` | 643, 678, 739, 795, 1030, 1055, 1175, 1185, 1209, 1216, 1265, 1275, 1318, 1371, 1737, 1879, 2071, 2945, 3026 |
| `platform/src/worker.rs` | 134 |
| `platform/tests/agent_enrollment.rs` | 837 |
| `platform/tests/billable_service_admission.rs` | 395, 596, 659, 879 |
| `platform/tests/blueprint_audit.rs` | 618, 653, 941 |
| `platform/tests/ci_runs.rs` | 323, 877, 1067 |
| `platform/tests/deploy_requests.rs` | 459 |
| `platform/tests/eula_training_provenance.rs` | 312, 733 |
| `platform/tests/reviewed_audit_dataset.rs` | 420, 871 |
| `platform/tests/service_requests.rs` | 736, 864, 945, 1040, 1077, 1156, 1235, 1320, 1389, 1561, 1706, 1767, 1889, 2381, 2948 |
| `platform/tests/task_requests.rs` | 415, 562 |
| `platform/tests/vision_acceptance.rs` | 488 |

### `platform-request-storage-released-and-bounded`

| File | Lines |
| --- | --- |
| `platform/docs/architecture.md` | 232, 238 |
| `platform/src/cancellation.rs` | 177, 491 |
| `platform/src/dispatch.rs` | 900 |
| `platform/src/requests.rs` | 369, 680, 716, 754, 1284, 1568, 1661, 1675, 2032, 2296, 2673, 2697, 3544 |
| `platform/src/snapshot_admit.rs` | 129 |
| `platform/tests/service_requests.rs` | 1036, 1071, 2950 |

### `sharp-land-gate-policy-from-trunk-and-no-build-scripts`

| File | Lines |
| --- | --- |
| `crates/sharp/README.md` | 38 |
| `crates/sharp/docs/git-backed-design.md` | 193 |
| `crates/sharp/docs/hooks-guide.md` | 53 |
| `crates/sharp/docs/hooks.md` | 21, 50, 103 |
| `crates/sharp/docs/server-config.md` | 17 |
| `crates/sharp/docs/whitepaper.md` | 235 |
| `crates/sharp/src/land.rs` | 174, 274, 408, 584, 726, 1157, 1385 |
| `crates/sharp/src/projection_git.rs` | 713 |
| `crates/sharp/src/rust_analyzer_client.rs` | 179 |
| `crates/sharp/src/semantic_merge.rs` | 510 |
| `crates/sharp/tests/integration.rs` | 249 |

### `studio-token-gate-origin-and-baseline`

| File | Lines |
| --- | --- |
| `studio/README.md` | 5 |
| `studio/RUNNING.md` | 92, 105, 121 |
| `studio/agent/publish.ts` | 57, 59 |
| `studio/chord-client-js/index.html` | 45 |
| `studio/chord-client-js/runtime.js` | 409 |
| `studio/chord-runtime-js/store.js` | 132 |
| `studio/chord-server-rs/src/server.rs` | 137, 139 |
| `studio/chord-server-rs/tests/ws_conformance.rs` | 95 |
| `studio/docs/architecture.md` | 148 |
| `studio/docs/prd.md` | 51 |
| `studio/docs/protocol.md` | 467 |
| `studio/server/hub.ts` | 30, 165 |
| `studio/server/index.ts` | 326, 328 |
| `studio/server/session.ts` | 199 |
| `studio/studio/bin/studio.ts` | 67, 108, 123, 182, 238, 301, 369, 393, 425, 475 |
| `studio/studio/server-ext.ts` | 83, 103, 193, 280, 299, 467, 495, 522, 525, 592, 748, 778 |
| `studio/studio/web/app.html` | 8, 203, 416 |
| `studio/test/publish-loop.test.ts` | 113, 134 |
| `studio/test/server.test.ts` | 46 |
| `studio/test/studio-chat-transcript.test.ts` | 112 |
| `studio/test/studio-ext.test.ts` | 456, 1067, 1213, 1341 |
| `studio/test/studio-picker.test.ts` | 57 |
| `studio/test/tooling-helpers.test.ts` | 129, 183, 200, 233 |
| `studio/vamp/harness.ts` | 375, 412 |

### `web-reference-server-bound-chord-role`

| File | Lines |
| --- | --- |
| `chord/README.md` | 23 |
| `melt/docs/deps.md` | 98 |
| `melt/examples/web-reference/Cargo.toml` | 33 |
| `melt/examples/web-reference/src/lib.rs` | 75, 382 |
| `melt/examples/web-reference/src/main.rs` | 109 |
| `melt/examples/web-reference/tests/web_reference.rs` | 154, 272, 974 |
| `melt/examples/web-reference/web/src/api.ts` | 18, 75 |
| `melt/examples/web-reference/web/src/components/chordScreen.ts` | 52, 67 |
| `platform/tests/stage5_surface.rs` | 213, 243 |
| `scripts/product-deps.toml` | 42 |
| `studio/chord-runtime-js/store.js` | 42, 127 |
| `studio/chord-server-rs/README.md` | 72 |
| `studio/chord-server-rs/src/bin/chord-server.rs` | 63 |
| `studio/chord-server-rs/src/server.rs` | 54, 63, 73, 272, 275 |
| `studio/chord-server-rs/src/vamp.rs` | 393 |
| `studio/chord-server-rs/tests/ws_conformance.rs` | 78, 178, 376 |
| `studio/test/chord-server-rs-conformance.test.ts` | 83 |
