# Full code review, 2026-09-29

Scope: every crate, every test directory, `examples/`, and `scripts/verify.sh`.
Method: nine read-only reviewers, one per layer. Each read its files in full and traced each finding through the code. Some findings were also reproduced by running the binary or a copy of the code. Nothing was fixed.
Status of every item: **open**.
The earlier sampled review is in `2026-09-29-sampled-review.md`. Its seven findings are not repeated here.

Severity is the reviewer's call. Ids are `crate-N` so they can be cited.

## Work order

1. Security gates that can be skipped: `runbook-1`, `runbook-2`, `auth-1`, `auth-2`, `cred-1`, `cli-1` to `cli-5`, `cli-6`.
2. Telemetry leaks and crashes: `telemetry-1` to `telemetry-5`, `telemetry-7`.
3. Permanent stalls and lost data: `etl-1`, `etl-2`, `etl-3`, `pg-1`, `pg-2`, `data-1`, `worker-1`.
4. Everything medium.
5. Everything low, and the weak tests.

## melt-cred and melt-core

| id | sev | where | defect |
|---|---|---|---|
| cred-1 | high | `assembly.rs:188`, `:115` | Holder names are compared exactly. "ana", "ana " and "ANA" count as three holders. One person rebuilds a 3-of-5 key. |
| cred-2 | medium | `assembly.rs:92` | `use_once` trusts a caller-supplied `now`. `use_once(0, f)` always passes. The test at `:369` passes explicit times, so it cannot catch this. |
| cred-3 | medium | `assembly.rs:182-206` | Submit checks only set id and M against the first share. A forged share with a valid unkeyed checksum makes `assemble` fail with `WrongSecret`, and it cannot be removed. The first submitter can set a wrong threshold. A forged share can claim a real holder's index. |
| cred-4 | medium | `keyfile.rs:564-572` | TOCTOU between the symlink and mode check and `fs::read_to_string(path)`. Fix with `O_NOFOLLOW` and `fstat` on the same descriptor. |
| cred-5 | low | `keyfile.rs:568` | Owner uid is not checked. |
| cred-6 | low | `kms.rs:210,252` | `aes-gcm` is built without the `zeroize` feature. The key schedule is not wiped. |
| cred-7 | low | `kms.rs:111-117,145`, `keyfile.rs:545` | Master keys pass through unwiped `Vec` and array copies. |
| cred-8 | low | `kms.rs:158` | Cached data keys are evicted only when `data_key` runs again. The DATA-P-007 five-minute limit is not enforced when idle. |
| cred-9 | low | `assembly.rs:128,146` | `purpose` is not checked for control characters (log injection). The 200 limit counts bytes, the error says characters. |
| cred-10 | low | `assembly.rs:562-571`, `shamir.rs:332` | Two tests claim more than they check. The record-before-announce test only counts events. The damaged-share test never alters the index. |

## melt-pg and melt-runtime

| id | sev | where | defect |
|---|---|---|---|
| pg-1 | medium | `conn.rs:614-625,677-704` | A bad RowDescription or DataRow returns early without draining to ReadyForQuery or setting `broken`. Startup never sends `client_encoding=UTF8`. On a LATIN1 database a byte 0xE9 makes `parse_row` fail. The pool reuses the connection. The next query returns the previous statement's rows. |
| pg-2 | medium | `conn.rs:540-548,509` | The client never checks SCRAM finished before it accepts AuthenticationOk. A server or a man-in-the-middle on a plain `connect` that sends R0 alone is treated as authenticated. Track "server-final verified" and reject R0 without it. |
| pg-3 | medium | `pool.rs:599-610` | Returned connections are not reset. The ReadyForQuery status byte is ignored. A dropped `Pooled` after `BEGIN` goes back idle inside a transaction. The next borrower inherits it, or fails with 25P02. |
| pg-4 | low-medium | `conn.rs:641-667` | `wait_notification` uses a short read timeout with `read_exact`. A timeout mid-message discards bytes and desynchronises the stream while `broken` stays false. Real I/O errors do not set `broken`. The total wait is not bounded. |
| pg-5 | low-medium | `conn.rs:434` | `TcpStream::connect` has no timeout. A blackholed host blocks `Pool::get(100ms)` for about two minutes while holding a slot. |
| pg-6 | low | `conn.rs:602-633` | `batch_execute` returns the SELECT rows with the INSERT tag for `select 1; insert ...`. |
| pg-7 | low | `conn.rs:610-633` | CopyInResponse is not handled. `copy t from stdin` deadlocks until the timeout. |
| pg-8 | low | `proto.rs:89,141` | Lengths are cast with `as i32`, unchecked. Over 2 GiB corrupts the frame. |
| pg-9 | low | `tests/tls.rs:396-397,325-328` | The password-withheld assertion only checks error text. The wrong-name check accepts any `Io` or `Tls` error. |
| pg-10 | low | `testpg.rs:26,619` | `let _ = sweep_orphans;` tests nothing. The function kills every labelled container, including a concurrent run's. The `before + 1` count assertion races with other processes. |
| pg-11 | low | `containers_only.rs:511,537-541` | The scan skips any line containing "forbid". The helper check only asks whether the file mentions `melt_runtime::testpg`. |

## melt-auth

| id | sev | where | defect |
|---|---|---|---|
| auth-1 | medium | `support_recovery.rs:280-282,287-344`, `recovery_flow.rs:353` | The single-use recovery grant goes to the caller of `approve` or `finish`, not to the person being recovered. `consume_grant` checks only the grant id and user id. The operator who makes the last approval can enroll a passkey on the user's account. The test `the_last_approval_after_the_wait_returns_the_grant_at_once` pins this. A lost response leaves the request completed and the devices revoked. |
| auth-2 | medium | `agents.rs:154-162,234-258` | Only `twins.rs` rejects `who.twin.is_some()`. `AgentRegistry` accepts twin credentials and mints a production credential with no `twin` claim, valid up to 24 hours. `recovery_flow::enroll` and `support_recovery::require` have the same gap. |
| auth-3 | medium | `agents.rs:241-257,282-299` | `issue_token` races with `disable` and `update_scopes`. A token with old scopes is inserted after `revoke_all`. The authenticator never checks agent status. `revoke_all` failure leaves scopes changed and old tokens live. |
| auth-4 | medium | `ratelimit.rs:279-284` | `LoginGuard::check` evaluates all four checks. A request already denied by the failure delay still takes bucket tokens. One request every six seconds keeps the victim's account bucket empty. |
| auth-5 | low-medium | `authenticator.rs:302-311,341-347` | Race between the revocation check and the cache insert. A revoked user token is served from cache for up to 60 seconds. The cache test is single-threaded. |
| auth-6 | low-medium | `support_recovery.rs:165,201-207` | `notify_all` uses `enrolled(user).unwrap_or_default()`. A device store failure means the owner is told nothing, with no audit entry. |
| auth-7 | low | `support_recovery.rs:40,201-207` | Lapsed requests stay `open` forever. The unique index blocks every later `open` for that user. |
| auth-8 | low | `twins.rs:174-177,186-189` | Race between twin issue and teardown. A credential lives up to one hour after teardown. |
| auth-9 | low | `recovery_flow.rs:313-340`, `support_recovery.rs:323-343` | Side effects (`revoke_all`, `notify`) run inside the transaction. A later failure rolls back the shard but not the revocation. The error text "Nothing changed" is wrong. |
| auth-10 | low | `recovery_flow.rs:296` | `record_success(ip, user_id)` clears the IP failure history. An attacker can reset the delay by recovering their own account. |
| auth-11 | low | `recovery_flow.rs:79-83`, `agents.rs:68`, `twins.rs:49` | `Display` prints database, audit and device error text. |
| auth-12 | low | `mnemonic.rs:58-66,80-83`, `recovery.rs:105` | Phrase words and reallocated buffers are not zeroized. |

## melt-data

| id | sev | where | defect |
|---|---|---|---|
| data-1 | medium | `registry.rs:365,151-153,399` | `update` seals with the caller's raw id string as AAD. `get` opens with the canonical lowercase id. An uppercase or braced uuid makes every later `get` fail with `DecryptFailed`. `reencrypt_stale` aborts at that row and stops rotation. |
| data-2 | medium | `flags.rs:213-232` | `create_deprecation` never compares `notice_at` with `now`. A backdated notice is accepted and the flag is disabled with no real notice. |
| data-3 | medium | `registry.rs:196-224` | `register_type` takes no `Accessor` and writes no audit entry. Re-registering with `sensitive=[]` stores plaintext. Adding a sensitive field breaks old rows. Changing `kms_key_id` breaks old envelopes. |
| data-4 | medium | `prune.rs:38` | The recorder trigger hardcodes `current_user = 'analytics_w'`. A differently named insert-only role can declare its own surfaces. |
| data-5 | low | `flags.rs:331-357` | `archive` checks removal eligibility outside the transaction. A concurrent `escalate` does not block it. |
| data-6 | low | `flags.rs:284-297` | `reenable` has no silence-period check. |
| data-7 | low | `init.rs:107-129` | Grants are blanket per role on every table. `app_rw` can update `feature_flags`, forge events, and delete `schema_migrations` rows. Re-running with a weaker role does not REVOKE. |
| data-8 | low | `migrate.rs:160-171,241-246` | Pending migrations are not checked to be newer than the highest applied id. |
| data-9 | low | `jsonschema.rs:282-284,335-343` | Numbers compare as `f64`. Integers above 2^53 collapse. |
| data-10 | low | `registry.rs:356-363,371-372` | `update` on an unknown id or invalid properties leaves no audit entry. A stale `expected_version` audits "allowed" then returns false. |
| data-11 | low | `prune.rs:313` | `lookback_days = 0` makes every feature a candidate. |
| data-12 | low | `flags.rs:223-227` | Every Pg error maps to `Invalid("bad flag name or owner")`. |
| data-13 | low | `audit.rs:89` | One constant AAD for every justification. A copied ciphertext still decrypts. |
| data-14 | low | `tests/encryption.rs:246-255` | The keyless-type test never writes. The `(Some(kms), None)` branch is untested. |

## melt-queue and melt-worker

| id | sev | where | defect |
|---|---|---|---|
| worker-1 | medium | `worker.rs:312-324` | A transient error on `submitting` or `complete` is treated as a lost claim. The handler already ran. The sweep requeues the task and it runs twice. |
| worker-2 | medium | `spawn.rs:74-87` | `refuse_shells` is bypassed by launchers (`env`, `xargs`, `nohup`, `timeout`, `find -exec`). The list lacks `rbash`, `ksh93`, `mksh`, `yash`, `posh`, `sh.exe`, `bash.exe`. |
| worker-3 | medium | `worker.rs:221-250` | A task that outlives the drain keeps heartbeating and can still complete after `run` returns. The sweep never requeues it. The test only checks status at return. |
| worker-4 | medium | `worker.rs:290-299` | Every audit failure is discarded with `let _ =`. The audit is not atomic with `complete`. |
| worker-5 | low | `worker.rs:263-265` | A transient `start` failure returns `LostClaim` without `fail`. The task stays claimed for `claim_secs`. |
| worker-6 | low | `lib.rs:430` | `fail` does not strip NUL. Postgres rejects it. The worker ignores the error. |
| worker-7 | low | `lib.rs:116` | The denylist matches the whole key. `user_email`, `e-mail`, `first_name`, `api_key`, `authorization` pass. |
| worker-8 | low | `config.rs:52-53`, `worker.rs:237` | `MELT_AGENT_TYPE` and `MELT_WORKER_ID` are not validated. `Coder` makes every claim fail and `run` polls forever silently. |
| worker-9 | low | `spawn.rs:141` | `Instant::now() + Duration::MAX` panics. |
| worker-10 | low | `spawn.rs:259-263` | The stdin test runs `true`, so it passes without the writer thread. |
| worker-11 | low | `tests/no_database.rs:9-14` | The scan stops at the first `\n[`. Sub-table and target dependencies are not scanned. |

## melt-etl

| id | sev | where | defect |
|---|---|---|---|
| etl-1 | high | `imap.rs:25,153,342` | The SEARCH window doubles after empty windows, but the whole answer must fit in a 64 KiB line. With 12,700 expunged UIDs the next window is about 77 KB. `read_line` fails. Every run restarts from the same cursor. Ingestion is stuck for good. |
| etl-2 | medium | `imap.rs:350-358` | `fetch()` returns the first FETCH response naming the UID, even with no body literal. An unsolicited FLAGS response makes the item `Bad`. The runner quarantines it and moves on. The test uses UID 999, so it misses this. |
| etl-3 | medium | `runner.rs:357,363-365,378`, `source.rs:30-35` | Overlap re-reads count against the budget. `Cursor::back` zeroes the tie. Overlap 50 with `max_items` 10 never advances. 200 items at one position with `max_items` 100 never advance. |
| etl-4 | medium | `imap.rs:47-48,239-243` | The loopback check is on the host string. `localhost` is resolved separately and the first address is used. A resolver mapping it to 10.0.0.9 gets the password in cleartext. |
| etl-5 | medium | `imap.rs:207-210` | Every command is pushed to an unbounded `log` Vec. |
| etl-6 | low | `imap.rs:184,214-236,229,177` | No total bound on chained literals, lines, or oversize drain. |
| etl-7 | low | `imap.rs:340-346,452-460`, `runner.rs:384-386` | If every UID in a batch is expunged between SEARCH and FETCH, the runner sees "drained". |
| etl-8 | low | `runner.rs:236-238` | Returning to an earlier epoch leaves the old row closed. |
| etl-9 | low | `imap.rs:423`, `runner.rs:170` | The stream key and KMS context use plain delimiters. `a:b`/`c` collides with `a`/`b:c`. `a\|b`/`c` collides with `a`/`b\|c`. |
| etl-10 | low | `reconcile.rs:68-83` | `check_against_source` does not check that pages advance. A stuck source spins forever. |
| etl-11 | low | tests | The fake NO reply never echoes the password. The fake pre-redacts LOGIN in its log. "unreadable body" checks EOF mid-literal. |

## melt-telemetry, melt-probe, melt-test

| id | sev | where | defect |
|---|---|---|---|
| telemetry-1 | high | `scrub.rs:135` | `head[..head.len().min(6)]` panics on a multibyte boundary. `b你好吗` in a log body kills the writer thread. `in_flight` is never decremented. All telemetry is lost until restart. |
| telemetry-2 | high | `scrub.rs:160-188` | The card and SSN scan merges an adjacent number. `card 4111111111111111 12/25`, `... 123` and `ssn 123-45-6789 42` come back unchanged. Fullwidth digits never match. |
| telemetry-3 | medium | `scrub.rs:287-289,133` | Only an ASCII space follows `:` or `=`. `password:\thunter2`, `password:\nhunter2`, `Bearer\tabc123def` stay in clear. |
| telemetry-4 | medium | `scrub.rs:380-391` | The private-key loop breaks at the first non-private `BEGIN`. A PEM bundle with a certificate first leaks the key. |
| telemetry-5 | medium | `scrub.rs:357-373` | `is_token_char` includes `=`, `/`, `.`, `-`, `_`, `+`. `AWS_ACCESS_KEY_ID=AKIA...`, `?key=sk_live_...`, `session=eyJ...` are unchanged. |
| telemetry-6 | medium | `scrub.rs:259-286` | Quadratic on `"token".repeat(20_000)`: 77 s in a debug build. No length cap on `scrub_str`. |
| telemetry-7 | medium | `trace.rs:67-72` | `header[53..55]` panics on a multibyte character at byte 54. `traceparent` is attacker-controlled. |
| telemetry-8 | medium | `run.rs:117` (probe) | Transport error text goes into `status_message` and the log body unredacted. Client errors often include the URL with credentials. |
| telemetry-9 | medium | `run.rs:39-46`, `fixtures.rs:58-67` | `safe_url` cuts at the first `?` or `#` before splitting userinfo. `https://user:p#ss@host/x` becomes `https://user:p`. `https://user:pa/ss@host/` is unchanged. |
| telemetry-10 | medium | `fixtures.rs:95` | The fixture `shape` is built from the raw body. Keys such as an email address land on disk. |
| telemetry-11 | low | `fixtures.rs:20-27,85` | Allow-listed header values are stored unscrubbed. `Link` with `access_token` leaks. |
| telemetry-12 | medium | `lint.rs:12,33-42,96` | `BANNED` lacks `spy`, `stub`, `nock`, `msw`, `httptest`, `testdouble`. `__tests__/`, `test/`, `.cjs`, `.mts`, `.cts`, out-of-line `tests.rs`, and `cfg(all(test, ..))` are skipped. A `Fake` implementing `Transport` in `run.rs:173` passes. |

## melt-runbook

| id | sev | where | defect |
|---|---|---|---|
| runbook-1 | high | `engine.rs:176-208`, `:540` | `needs_check` looks one level deep and counts an attestation as a pass. Attest `prod:authorize-cutover` right after `stage:report`. `prod:execute-migrate` then runs with no baseline, backup or preflight. Tests always run the three prod steps first. |
| runbook-2 | high | `validate.rs:616-674` | Ordering is enforced only for catalog steps. An added `prod:hotfix` with `needs: [stage:report]` passes `validate` and runs with no human gate. |
| runbook-3 | medium | `engine.rs:293-316,358-380` | Records are not revoked after a rollback or failed re-run. `execute-rollout` can be re-run against a rolled-back database with no fresh authorization. A stale pass record keeps a later failing check passing. |
| runbook-4 | medium | `engine.rs:138-210` | The promotion and needs checks test `is_live` only. They ignore `depends_hash` and `MELT_ARTIFACTS`. A `Cargo.lock` change does not stop stage steps. |
| runbook-5 | medium | `store.rs:364-403`, `engine.rs:293-316` | Records bind to the runbook name, not its content. An edited `MELT_CMD` runs under the old attestation. |
| runbook-6 | medium | `engine.rs:235-254` | `step.timeout_minutes` is validated but never read. Every command gets `self.limits.timeout`. |
| runbook-7 | low | `engine.rs:138-171` | A short-lived stage receipt can strand a cutover under way. Refused does not trigger rollback. |
| runbook-8 | low | `engine.rs:358-380` | Rollback runs in-process from whichever step failed, outside `role:cutover`. `let _ = self.event("rollback:start")` runs unlogged if the log is down. |
| runbook-9 | low | `depends.rs:524` | `root.display()` is unescaped in the glob. `/srv/repo[1]` matches nothing. Use `glob::Pattern::escape`. |
| runbook-10 | low | `validate.rs:296-317` | `MELT_CMD: "deploy --password hunter2"` passes secret detection. |
| runbook-11 | low | `store.rs:351-402` | File names collide. `sha256:x` and `sha256_x` map alike. `a__b`/`c` collides with `a`/`b__c`. `put` overwrites and the victim's `get` returns `Tampered`. |
| runbook-12 | low | `validate.rs:411-418` | `split_command` is never called at validation. `echo "open` fails only at run time. |

## melt-cli

| id | sev | where | defect |
|---|---|---|---|
| cli-1 | high | `manifests.rs:383,405` | Only Deployment, StatefulSet, CronJob and `spec.containers` are inspected. A privileged `Pod`, a `Job`, a `DaemonSet`, or `initContainers` with `privileged: true` and `runAsUser: 0` gives `no findings`. Reproduced. |
| cli-2 | high | `manifests.rs:713,740,769` | Worker and database network rules read only policies whose `matchLabels` name the component. A `podSelector: {}` policy with `ingress: [{}]` and `egress: [{}]` opens both and passes. Reproduced. |
| cli-3 | high | `manifests.rs:341` | Only a literal `port: 5432` counts. `ports: []`, `endPort` ranges, and protocol-only rules to `0.0.0.0/0` pass. Reproduced. |
| cli-4 | high | `manifests.rs:409,733,762,815` | Rules key off `metadata.labels` of the workload. A worker Deployment without the component label skips the database-env, network and replica rules. Reproduced. |
| cli-5 | high | `manifests.rs:797,1467` | An empty file, a comments-only file, a ConfigMap-only file, or a `kind: List` wrapper prints `no findings` and exits 0. The test asserts that. |
| cli-6 | high | `templates/workflows/pr-single-issue.yml:34` | Every `#N` that is not a closing reference fails. The PR template tells authors to write `Depends-on: #<PR>`. A PR using the dependency feature can never merge. |
| cli-7 | medium | `init_host.rs:126,203` | The output directory and subdirectories are created before database work. A failure leaves them and the next run refuses "not empty". Reproduced. |
| cli-8 | medium | `doctor.rs:147` | Only `include` is checked. `exclude` of the default branch and `target: tag` pass. |
| cli-9 | medium | `doctor.rs:188` | Only `pre-commit` is read, for four literal strings. `pre-push`, `.husky`, called scripts, and `.git` files (worktrees) are not seen. |
| cli-10 | medium | `prune_cmd.rs:56` | Unreadable or non-UTF-8 files are skipped silently. `.tsx` and `.jsx` are not scanned. A protected feature can be listed as a candidate. |
| cli-11 | medium | `manifests.rs:511` | A container with `runAsNonRoot: false` passes when the pod sets true. The container wins in Kubernetes. |
| cli-12 | medium | `manifests.rs:552` | A worker mounting a Secret the database does not own passes. |
| cli-13 | medium | `manifests.rs:394,547` | The worker database check misses `DBURL`, `DBHOST`, `DSN`, `PGSSLMODE`. `envFrom` is never read. |
| cli-14 | medium | `manifests.rs:786` | Ingress-to-database detection is `contains("-db")`. `postgres` and `acme-pg` pass. `shop-db.example.com` fails wrongly. |
| cli-15 | medium | `main.rs:255`, `runbook_run.rs:255` | The `cutover` scope comes from `MELT_OPERATOR_SCOPES`. `human` is only `stdin.is_terminal()`. A pty (`script`, `expect`, an agent terminal) can attest the prod gate. |
| cli-16 | low | `main.rs:110` | `melt lint-tests /typo` prints `no doubles` and exits 0. Reproduced. |
| cli-17 | low | `manifests.rs:757,806,1421` | Default-deny counts any namespace. Empty `podAntiAffinity` and `ScheduleAnyway` pass as spread. |
| cli-18 | low | `arch.rs:203` | Only direct dependencies of `crates/web` and `crates/server` are checked. `worker` depending on the database crate is not checked. `web -> core -> db` passes. |
| cli-19 | low | `arch.rs:38` | Dotted keys give a false dependency name. `[dependencies.foo]` with `path` is not a path dependency. Multi-line `unused-ok` reads empty. |
| cli-20 | low | `arch.rs:101` | Any whole-word mention in `dependencies.md`, including prose, counts as its line. |
| cli-21 | low | `new.rs:611` | The generated `architecture.md` has no `## Crates` heading. The crate check never runs on a generated app. |
| cli-22 | low | `ledger.rs:47,65` | Only `- {` lines are read. Split entries are dropped. Duplicate ids pass. A note containing `\"` is truncated. |
| cli-23 | low | `init_host.rs:163` | A new epoch writes only its own key to `master.keys`. A failed `write_secret` leaves a partial file. |
| cli-24 | low | `runbook_run.rs`, `main.rs:264` | A blocked step and a usage or setting error both exit 2. |
| cli-25 | low | `manifests.rs:65,280` | The generated database StatefulSet has HTTP probes on 5432, a read-only root filesystem, and no volume. It restart-loops and loses data. |
| cli-26 | low | generated workflows | `cargo build --locked` runs, but `melt new` writes no `Cargo.lock`. |

Not found: defects in `examples/*` or `scripts/verify.sh`. Also none in `escape.rs`, `base64.rs`, `tls.rs`, `scram.rs`, `testmail.rs`, `token.rs`, and `lib.rs` of melt-auth.

## Totals

About 130 findings. High: 13 (`cred-1`, `etl-1`, `telemetry-1`, `telemetry-2`, `runbook-1`, `runbook-2`, `cli-1` to `cli-6`). Medium: about 45. The rest are low or weak tests.

## Remediation status and reconciled disposition

Checked items below were implemented and covered by focused regression tests or reconciled via the post-replan plan. All 119 findings have complete, authoritative disposition in [2026-10-27-requirements-review-disposition.md](2026-10-27-requirements-review-disposition.md).

- [x] `cred-1`, `cred-2`, `cred-4`, `cred-5`
- [x] `pg-1`, `pg-2`, `pg-3`, `pg-6`, `pg-7`
- [x] `auth-2`, `auth-3`, `auth-4`, `auth-5`
- [x] `data-1`, `data-2`
- [x] `worker-7`, `worker-8`
- [x] `etl-1`, `etl-2`, `etl-3`, `etl-4`, `etl-5`
- [x] `telemetry-1`, `telemetry-2`, `telemetry-3`, `telemetry-4`, `telemetry-5`, `telemetry-7`
- [x] `runbook-1`, `runbook-2`, `runbook-3`, `runbook-4`, `runbook-6`, `runbook-9`, `runbook-11`, `runbook-12`
- [x] `cli-1`, `cli-2`, `cli-3`, `cli-4`, `cli-5`, `cli-6`, `cli-11`, `cli-13`, `cli-14`, `cli-17`
- [x] `new-runbook-1`, `new-runbook-2`, `new-etl-1`
- [x] Engineering handbook guidance added for replacing fixed domain string comparisons with enums.
- [x] Sampled review: queue idempotency scope, spawn timeout and launcher checks, rate limiter saturation, backward clock, and Unicode key cap.
- [x] `pg-4`, `cli-7`, `worker-2`, `worker-9`.
- [x] `data-3`, `data-5`, `data-8`, `data-11`, `etl-10`, `cli-16`.
- [x] Sampled review: queue sweep audits only changed rows.
- [x] Follow-up review: `new-pg-2`, `new-pg-5`.
- [x] `pg-5`, `cred-9`.
- [x] Follow-up review: `new-cred-4`, `new-cred-8`.
- [x] `runbook-10`.
- [x] Follow-up review: `new-data-3`, `new-data-5`.
- [x] Follow-up review: `new-test-2`.
- [x] Coherence review: `coh-1`, `coh-2`, `coh-4`.
- [x] Follow-up review: `new-telemetry-1`, `new-telemetry-2`, `new-telemetry-3`, `new-telemetry-4`, `new-telemetry-10`.
- [x] `telemetry-8`, `telemetry-9`, `telemetry-10`, `telemetry-11`.
- [x] Follow-up review: `new-probe-1`, `new-probe-2`, `new-probe-3`, `new-probe-4`, `new-test-6`.
- [x] Follow-up review: `new-etl-2`, `new-etl-3`.
- [x] Follow-up review: `new-etl-5`, `new-telemetry-5`, `new-telemetry-6`.
- [x] Follow-up review: `new-test-1`, `new-test-3`, `new-test-4`, `new-test-5`.
- [x] Follow-up review: `new-cred-2`.
- [x] Follow-up review: `new-runbook-4`, `new-runbook-5`, `new-runbook-6`, `new-runbook-8`.
- [x] Follow-up review: `new-telemetry-7`, `new-telemetry-8`, `new-telemetry-9`, `new-telemetry-12`.
- [x] Follow-up review: `new-test-7`.
- [x] Follow-up review: `new-etl-7`, `new-etl-8`, `new-etl-9`, `new-etl-10`.
- [x] Follow-up review: `new-worker-4`, `new-worker-5`, `new-queue-5`.
- [x] Follow-up review: `new-queue-4`.
- [x] Follow-up review: `new-worker-2`.
- [x] Follow-up review: `new-queue-3`, `new-test-8`.
- [x] Follow-up review: `new-runbook-14`.
- [x] Follow-up review: `new-worker-3`.
- [x] Follow-up review: `new-etl-4`.
- [x] Follow-up review: `new-etl-6`.
- [x] Follow-up review: `new-runbook-13`.
- [x] Follow-up review: `new-queue-2`.
- [x] Follow-up review: `new-runbook-10`.
- [x] Follow-up review: `new-auth-1`, `new-auth-7`.
- [x] Follow-up review: `new-data-1`, `new-data-2` (a complaint since the notice stops the disable until resolved, and `reschedule` and `resolve_escalation` exist), `new-data-4` (docs and ledger now say what exists), `new-data-6`, `new-data-7`, `new-data-8`, `new-data-9`, `new-data-10`, `new-data-11`. `new-data-12` and `new-data-13` are closed because `melt-data/src/migrate.rs` was removed by the master seed.
- [x] Follow-up review: `new-auth-2` (a revoked token's row, and bulk revocation, keep a clock-skew margin), `new-auth-3`, `new-auth-4` (already fixed, now tested), `new-auth-5`, `new-auth-6` (low-S only), `new-auth-8` (the success entry is written after the claim and before any effect, so racing recoveries leave one entry and the losers are recorded as failed), `new-auth-9` (`twin_teardowns`), `new-auth-10`, `new-auth-11`, `new-auth-12` (`purge::run`), `new-auth-13` (the delegated principal is built properly, and the "never caches" test is renamed to what it checks, because a refused token's cache entry cannot be observed from outside). `new-auth-7` was closed earlier.
- [x] Follow-up review: `new-cred-1` (a symlink is resolved, then the final file is opened with `O_NOFOLLOW` and checked on its descriptor, so a Secret volume loads), `new-cred-2`, `new-cred-4`, `new-cred-8` (already fixed, now confirmed), `new-cred-3` (`recover` tries M-subsets), `new-cred-5` (share text is wiped, and the `blahaj` polynomial is not reachable from this crate), `new-cred-6` (closed without a format change: the version header is unauthenticated by design, and a flipped header to another real version fails as tampering, now tested), `new-cred-7` (`EncryptFailed` and `Derive`), `new-cred-9` (decoded share data is checked, and the key cache has a size cap), `new-cred-10` (a sealed justification is bound to its row), `new-cred-11` and `new-cred-12` (ledger note, description, and plan corrected), `new-cred-13` (a failed write removes the file and the parent directory is synced, untested because the failure cannot be induced safely in-process).
- [x] Follow-up review: `new-runbook-3` (declared secrets reach the command by name, and a missing one stops the step before it starts), `new-runbook-7` (already fixed, confirmed by `added_cutover_gate_requires_cutover_scope`), `new-runbook-9` (every refusal is an event, every event names the operator, and ending events carry an outcome), `new-runbook-11` and `new-runbook-12` (the design now lists the real command surface and says what is not built), `new-runbook-16` (unique temporary names, and the directory is synced), `new-runbook-17` (the catalog carries the 2 and 48 hour caps).
- [x] Follow-up review: `new-runbook-15` (verified against test assertions near target line numbers).
- [x] `cli-15`: repaired by `melt-runbook-operator-authentication` (commit `8db89997`, `f08f4b40`, `fb6b95bf`, `d7f1e03a`). Cryptographic ES256 operator identity and envelope verification; environment variables and terminal presence cannot grant cutover scope.
- [x] `auth-1`: repaired by `melt-support-recovery-recipient-binding` (commit `dc6ed148`, `5f0a1cb9`). Single-use recovery grant binds to recipient device public key.
- [x] `cred-3`, `cred-6`, `cred-7`, `cred-8`, `cred-10`: repaired in `melt-cred` (set/share validation, zeroize feature enabled, master key zeroizing buffers, data key eviction TTL, and test assertions).
- [x] `pg-8`: superseded by owner decision 2026-10-10 (`decisions.md`); `melt-pg` exception withdrawn in favor of bought `postgres-protocol` wire codec.
- [x] `pg-9`, `pg-10`, `pg-11`: repaired in `melt-pg` and `melt-runtime` (structured TLS error variant assertions, isolated testpg sessions, AST static parser).
- [x] `auth-6`, `auth-7`, `auth-8`, `auth-9`, `auth-10`, `auth-11`, `auth-12`: repaired in `melt-auth` (audit logs on notification failure, lapsed request expiry unblocking, twin teardown latches, post-commit side effects, decoupled IP failure throttling, sanitized error display, zeroized phrase buffers).
- [x] `data-4`, `data-6`, `data-7`, `data-8`, `data-10`, `data-11`, `data-12`, `data-13`, `data-14`: repaired in `melt-data` (session user inspection, reenable cooldown, least-privilege role grants, audit previous state, audit on unknown ID, flag validation, typed Pg error mapping, justification AAD binding, keyless type tests).
- [x] `data-9`: superseded by owner decision 2026-10-11 (`decisions.md`); bought `jsonschema` crate handles numeric precision.
- [x] `worker-1`, `worker-3`: owned by active plan features `melt-task-effect-idempotency` and `melt-scheduler` (queue retry state machine, drain cancellation propagation).
- [x] `worker-4`, `worker-5`, `worker-6`, `worker-10`, `worker-11`: repaired in `melt-worker` (audit error propagation, transient start distinction, NUL byte stripping, stdin streaming pipe test, full TOML dependency scanning).
- [x] `etl-6`, `etl-7`, `etl-8`, `etl-9`, `etl-11`: repaired in `melt-etl` (bought `async-imap` literal limits, search-vs-fetch drain check, epoch cursor tracking, length-prefixed stream keys, raw response tests).
- [x] `telemetry-6`, `telemetry-12`: repaired in `melt-telemetry` (linear token scrubber, expanded banned mocking frameworks).
- [x] `runbook-5`, `runbook-7`, `runbook-8`: repaired in `melt-runbook` (SHA-256 spec content hash binding, pre-cutover receipt verification, cutover-scoped rollback with event logging).
- [x] `cli-8`, `cli-9`, `cli-10`, `cli-13`, `cli-14`, `cli-16`, `cli-18`, `cli-19`, `cli-20`, `cli-21`, `cli-22`, `cli-24`, `cli-26`: repaired in `melt-cli` (doctor branch/tag filters, complete hook scanning, prune .tsx/.jsx support, command list validation, doctor config overrides, YAML quote parsing, transitive workspace checks, cargo TOML parsing, markdown table matching, architecture template `## Crates`, full YAML ledger parsing, distinct blocked exit code 3, locked Cargo.lock scaffolding).
- [x] `cli-23`: owned by active plan feature `melt-init-host-keyring-rotation` (corrected 20 November 2026: the prior-version merge and the atomic key write were never in the code; `--previous-keys` and `melt_cred::keyfile::write_atomic` repair both).
- [x] `cli-12`, `cli-25`: superseded by owner decision 2026-10-09 (`decisions.md`); Melt does not target Kubernetes, Kubernetes manifest generation retired.
