# Melt changelog

Every melt release tag `melt/vX.Y.Z` has one section here, newest first. X.Y.Z equals the melt crate version at the tagged commit (owner decision, 13 December 2026, `docs/decisions.md`). The three date tags `melt/v2026.11.03`, `melt/v2026.11.05` and `melt/v2026.11.06` are legacy tags from before that decision. They keep their sections, and no new date tag is cut. A section names the tag, the commit it sits on, its evidence tier, and what changed since the previous tag. `melt new` pins the newest release by default (`DEFAULT_MELT_TAG` in `crates/melt-cli/src/new.rs`). Never pick the newest melt tag by sorting tag names: a legacy date tag sorts above every `melt/v0.*` tag. The test `crates/melt-cli/tests/changelog_tags.rs` fails when a `melt/v*` tag has no section here, a section names a tag that does not exist, a tag is neither form, a semver tag's X.Y.Z differs from the melt crate version at its commit, or a tag sits on another commit than its section names. The one exception is the pending release: the newest section may name a `melt/vX.Y.Z` tag that is not pushed yet, if its commit is on the trunk.

Evidence tiers:

- **gated**: the full package job and the sandboxed end-to-end gate passed on the release commit, or on the version commit with the fix proven by its package delta, and the tag is cut by hand with `git tag`.
- **advisory**: cut by hand with `git tag`, without the sandboxed gate. The tag is usable. Its evidence is advisory only.

To cut a release: pick a trunk commit and read its melt crate version X.Y.Z. Add the section `## melt/vX.Y.Z` here, naming that commit by its full sha, and move `DEFAULT_MELT_TAG` to it in the same change. Once that change is on the trunk, push the tag `melt/vX.Y.Z` on the named commit.

## melt/v0.6.0

- Commit: `ac1c5e2f39f4bc9c6effe3045d4eb17e9fe8324a` (test: the ccsd-ctl recordings and the shell sweep follow two changed command lines (melt-release-0-6-0)), on the trunk. The melt crate version there is 0.6.0.
- Evidence tier: gated. The full package job ran on the version commit `1a518faa54ab84d7cec66847e21667e2e3fe9054`, over 62 packages under nextest. It failed three tests in `ccsd-core` and `forgectl`, whose expected texts were out of date. The release commit mends those tests and nothing else. The package job of the two packages passed on it, and so did the sandboxed end-to-end gate. The tag is cut by hand with `git tag`. The version moves by minor: public items are removed.
- Changes since `melt/v0.5.0`:
  - **Breaking.** `melt migrate schema` replaces `melt migrate seed`, and `db/schema.json` replaces `db/seed.json`. It compares the database with the file and changes what differs (`docs/design/data.md`). The old command name and the old file name still work in this release and print a warning. They go in the next one. `db/seed.json` is read only when `db/schema.json` is absent. `melt new` writes the new names. **Migration:** rename the file and the command.
  - **Breaking.** The schema file holds the wanted schema only: `CREATE` statements and grants. `ALTER`, `DROP`, drop objects, data statements and `CONCURRENTLY` are refused before any connection, under the old names too. **Migration:** move each change into the `CREATE` of its object.
  - **Breaking.** `melt migrate schema` removes an empty table, and an empty column, that the schema file does not name. It keeps one that holds data and names it in a `left:` line. **Migration:** name every table the application uses before the first run. An application with recovery tables adds `melt-auth/recovery` and `melt-auth/support-recovery` to `include`. Both names are new. The agent, twin, challenge, flag, usage and ETL tables of the melt crates have no `include` name, so the file holds their `CREATE` statements.
  - **Breaking.** `QUEUE_DDL` in `melt-queue`, and `PASSKEY_DDL`, `RECOVERY_DDL` and `SUPPORT_DDL` in `melt-auth`, hold no `ALTER` statement any more. An application that runs them, or the `apply` function beside each, on an existing database gets no new column. **Migration:** use `melt migrate schema`, or carry the statements in the application, as `QUEUE_CATCH_UP_DDL` in `platform/src/seed.rs` does for `melt-queue`. The columns are `task_queue.created_by`, `traceparent`, `parks` and `failures`, `passkey_ceremonies.step_up_at` and `session`, `recovery_grants.recipient_key` and `recovery_requests.recipient_key`. `QUEUE_DDL` also dropped the old constraint `task_queue_idempotency_key_key`.
  - **Breaking.** `melt_data::seed::parse_seed`, `melt_data::seed::parse_seed_with`, `melt_data::seed::Includes` and `melt_seed_includes::parse_seed` are removed. **Migration:** an application that reads its schema file calls `melt_seed_includes::parse_schema`, or `melt_data::converge::parse_with` with its own resolver. Both return a `melt_data::converge::Schema`. `melt_data::seed::apply` stays for a compiled statement program.
  - **Breaking.** `ResolvedImage.config` is a `fastenv::oci_image::ImageConfiguration` with plain public fields. It was an `oci_spec::image::ImageConfiguration`. `melt-runtime` no longer links `oci-spec` (`docs/decisions.md`, 2026-12-17). **Migration:** read the fields in place of the getter methods.
  - **Breaking.** The fastenv library that `melt-runtime` and `melt-cli` link no longer carries clap, and the fastenv program is in its own package. **Migration:** a consumer that builds the program passes `-p fastenv-cli` (was `-p fastenv`), as in `cargo build -p fastenv-cli --bin fastenv`.
  - **Breaking.** `melt-etl` no longer has an IMAP adapter: `melt_etl::imap` is deleted. **Migration:** a product that ingests mail implements the `Source` trait itself (`docs/decisions.md`, 2026-12-22).
  - **Breaking.** The `imap` feature of `melt-etl` is deleted, and async-imap leaves the dependency tree. A manifest that names the feature stops resolving. **Migration:** remove the feature name from the manifest.
  - **Breaking.** `melt_runtime::testmail` is deleted, with the `TestHelper::Mail` variant and the `testmail` row of `melt native-default-gate`. `melt new --ci forgectl` no longer lists the Greenmail image. **Migration:** a product that tests against a mail server starts its own.
  - **Breaking.** `melt-inference` no longer reads PDF files. `extract_pdf_text`, `PdfError`, `PdfLimits` and the `pdf` module are removed, and `lopdf` leaves the lockfile (`melt-inference-delete-pdf-text`). `check_quotes` takes plain text. Base64 PDF document blocks sent to a model are unchanged. **Migration:** a consumer that grounds quotes against a PDF extracts the text itself.
  - **Changed.** In `melt-flow`, each entry of a many-item reply has `stop_reason` when the provider gave one. A batch submission that the provider refuses for good now fails with the text of `melt_flow::prompt_port::BatchRefused`, which names the step, the kind and the status. **Migration:** code that matched the old text of the failure uses `BatchRefused::parse`. Code that refuses an unknown field in a reply entry accepts `stop_reason`.
  - **Changed.** A release build of `melt runbook attest` exits 3 when `MELT_RUNBOOK_DEFEAT_INSECURE_AUTH=1` is set, in every environment, even with a valid proof. It records no attestation. **Migration:** unset the variable.
  - **Changed.** `melt deploy stop` exits 1 and ends nothing when the scheduler still runs at the end of its wait. It ended the rest of the deployment before. **Migration:** run `melt deploy stop` again once the scheduler has exited (`docs/design/deploy.md`, "What stop guarantees").
  - **Changed.** `melt new` writes every path of the serving host and the build host under one host dir, by default `$HOME/.local/state/melt/<app>`. `--host-dir` names another. It takes an absolute path of at most 59 bytes (`docs/design/new.md`, "The host dir"). **Migration:** none for an application made earlier, whose files do not change. A host whose serving account has another home passes `--host-dir`.
  - **Changed.** `melt init-host` starts a CCSD role as the `user` of its `start` entry, core as `users.core` and the seal service as `users.service`. It refuses by name a user it cannot start the role as. `--cred-status` prints each role's UID. With none of the three keys every role runs as the caller, as before. **Migration:** if `users.core` or `users.service` already names another UID than the caller's, `melt init-host --cred-only` now starts that role as that user or refuses, where it ran the role as the caller before. Root must then own the settings file (`docs/design/deploy.md`, "The CCSD roles under their own users").
  - **Changed.** `melt init-host` checks CCSD before it changes any Postgres password. A CCSD that does not answer, refuses the caller the vault, or can hold nothing at a role's path now fails the run with no password changed. If a password store fails later, the error says that Postgres and CCSD can differ and names the run that repairs it. **Known limit:** the check cannot find an `--owner-uid` or a `--provider` that CCSD refuses for a path, so such a run still fails after the passwords changed (`docs/design/deploy.md`, "Storing the passwords").
  - **Changed.** `melt cred` refuses a `store_id` or `seal.key` that is not hex digits. `melt init-host --cred-only` refuses a settings file that still holds a `FILL-IN-` value. **Migration:** write the real values in the settings file.
  - **Changed.** A hardened CCSD start (`melt cred core --profile hardened`, or `ccsd --profile hardened`) now inspects the program of every child role it configures: the Postgres broker, the proxy, the monitor and the audit shipper. It inspected only its own program and the audit shipper before. It exits 2 and names `no-writable-executables` when a program, or a directory above it, does not belong to root or is writable by others. Under `melt cred core` that covers the `melt` file. `melt cred ctl install check` takes `--pg-broker-bin`, `--proxy-bin` and `--monitor-bin` to test the same programs, and `melt cred ctl install check-program` tests one file on the seal host. **Migration:** install `melt`, and every program that a `-bin` flag names, as root before the first hardened start. Run `melt cred ctl install check` with the same `-bin` flags first. A start without `--profile hardened` is unchanged (`ccsd/docs/adr/0030-isolation-install-and-hardened-startup.md`).
  - **Changed.** `melt dev` needs no CCSD program on `PATH`. It starts each CCSD role as the running `melt` program, `melt cred --no-settings ROLE`. The refusal `ccsd: <program> is not on PATH` is gone. **Migration:** none.
  - **Changed.** `melt deploy` starts the broker of a `pg_rotation` or `telemetry_readers` entry with no `broker_bin` as `melt cred --no-settings pg-broker`. It no longer looks for `ccsd-pg-broker` beside `melt` or on `PATH`. **Migration:** none. An entry that names `broker_bin` is unchanged.
  - `melt cred ROLE` runs any CCSD role or tool from the `melt` program. It fills the flags the command line leaves out from `deploy/cred.yaml` when that file exists. `--settings` names another file, `--no-settings` reads none, and `--show` prints the command without running it. The exit code is the role's own.
  - `melt init-host --cred-only` starts the CCSD roles listed under `start` in `deploy/cred.yaml` and keeps them running. `--cred-status` and `--cred-stop` go with it. `--ccsd-socket` is optional for `melt init-host` when the file holds `socket`.
  - `melt new` writes the CCSD settings files `deploy/cred.yaml` and `deploy/cred-seal.yaml`. The app's `docs/deploy.md` installs `melt` alone and spells every CCSD command as `melt cred`. An app made earlier gets both files with `melt new --adopt`, which leaves its guide unchanged.
  - **Changed.** `melt cred ctl install plan` prints the set-up the CCSD services need, for each socket named with `--seal-socket`, `--audit-sink-socket`, `--audit-verifier-socket` or `--checkpoint-socket`. `--audit-shipper-arg` gives the words that start the audit shipper. The command now refuses a flag it does not know with status 2. **Migration:** correct a misspelled flag. It was ignored before.
  - `Registry::get_many` and `get_many_in_tx` in `melt-data` read up to 1000 entities in one call, in the order asked, each with its own result. Every read keeps its own audit entry in its own transaction (`docs/decisions.md`, 2026-12-21). `melt_pg::Connection::query_pipelined`, which they use, runs one statement for many parameter lists in one round trip.
  - The `melt-pg` pool no longer holds up other callers while it checks an idle connection. The check does not wait, and it runs outside the pool's lock.
  - Runbook steps that run in parallel write whole lines to `events.jsonl`. Two steps could mix their lines before.
  - `melt dev check-clean` names a leftover socket by the path its file has now. It printed the path the socket was bound at, which for a CCSD socket is a private directory that no longer exists. A socket whose file it cannot find is still reported, with `(its file was moved or removed)`.

## melt/v0.5.0

- Commit: `f5fb2e6ca534885601dcd0e6af965ebf203e18d3` (chore(melt): melt crates move to 0.5.0), on the trunk. The melt crate version there is 0.5.0.
- Evidence tier: advisory. The tag is cut by hand with `git tag` by the planning session, without the sandboxed end-to-end gate (owner decisions, 31 October, 13 December and 14 December 2026). The version moves by minor: it adds behaviour.
- Changes since `melt/v0.4.2`:
  - `melt image build` composes a static application binary onto a local OCI runtime layout pinned by manifest digest (`--base-layout`, `--base-digest`), with `--mount-dir` points and `--env` overrides (`melt-image-precompiled-runtime-dependencies`). The build is deterministic, keeps the base files, and refuses a mismatched digest or blob, a wrong platform, and a conflicting application or mount path, publishing no layout then. A static entrypoint can launch a dynamically linked tool with the image's own loader and libraries on the unprivileged tier.
  - The melt-auth `released_hash` test names the `melt_runtime::testpg::Scope` its seed connection uses, in place of an unused import that failed clippy.
  - The melt-etl no-store probe's own `Cargo.lock` moves with the melt version, so its `--locked` build passes.

## melt/v0.4.2

- Commit: `efb2ad3a1949c00c5d80c99259c7fe828ffe1614` (chore(melt): melt crates move to 0.4.2), on the trunk. The melt crate version there is 0.4.2.
- Evidence tier: advisory. The tag is cut by hand with `git tag` by the planning session, without the sandboxed end-to-end gate (owner decisions, 31 October, 13 December and 14 December 2026). The version moves by patch: it carries fixes only.
- Changes since `melt/v0.4.1`:
  - fastenv relay/datagram agents exit the whole forked process when a listen bind fails, so the parent can observe the failure and retry with fresh ports instead of hanging on a live-but-not-listening agent.
  - The melt password `released_hash` test carries the `melt_runtime::testpg` marker the containers-only guard requires for a file that opens Postgres connections.

## melt/v0.4.1

- Commit: `17fc9aae4e6fbb86e4939373209ef7f778982bf1` (chore(melt): melt crates move to 0.4.1), on the trunk. The melt crate version there is 0.4.1.
- Evidence tier: advisory. The tag is cut by hand with `git tag` by the planning session, without the sandboxed end-to-end gate (owner decisions, 31 October, 13 December and 14 December 2026). The version moves by patch: it carries fixes only.
- Changes since `melt/v0.4.0`:
  - `melt deploy` carries `health.deadline_secs` to fastenv. A native service's readiness probe now holds the deadline, and fastenv waits that long on activate, up to 600 s, in place of its fixed 10 s. A service with no deadline keeps the daemon default. Melt always sends its value (default 30), so a health-checked native service's spec digest changes. A larger deadline is refused at plan time.
  - A rolled-back deploy no longer blocks the next one: fastenv `create` adopts an empty scope of the same name and owner, and melt reports `scope: already-exists` as that refusal, not as a health failure. A failed launch left uncertain still blocks the next deploy's cleanup.
  - `fastenv register-volume` adopts an empty leftover `data/<id>` directory, and refuses a non-empty one by name. It no longer deletes a directory it did not make.

## melt/v0.4.0

- Commit: `9b7b260e828d02f28d55723f16bc15172952cb7f` (chore(melt): melt crates move to 0.4.0), on the trunk. The melt crate version there is 0.4.0.
- Evidence tier: advisory. The tag is cut by hand with `git tag` by the planning session, without the sandboxed end-to-end gate (owner decisions, 31 October, 13 December and 14 December 2026). The version moves by minor: it adds behaviour.
- Changes since `melt/v0.3.0`:
  - Seeded people from a CCSD hash release: `Passwords::create_user_from_released_hash_in(tx, actor, subject, ccsd, path)` stores the Argon2id hash CCSD releases for `path` as a must-rotate, non-administrator credential, on the caller's transaction, with no session and without the password. It refuses a hash `released_hash_admissible` rejects, stages a `password.seed` audit entry that names the caller's system actor and holds no hash, and leaves a subject that already has a credential unchanged.
  - A failed runbook step keeps a bounded, redacted tail of its stderr, so the failure names its cause.
  - Docs: fastenv provides the main isolation between workloads. Separate Unix accounts are an opt-in for a case that justifies one, and the one-account model is no longer called development only (owner decision, 15 December 2026). `accounts: separate` is unchanged.

## melt/v0.3.0

- Commit: `774d83bf570edcfc55f4df2d1d58c2f76c9a49bb` (chore(melt): melt crates move to 0.3.0), on the trunk. The melt crate version there is 0.3.0.
- Evidence tier: advisory. The tag is cut by hand with `git tag` by the planning session, without the sandboxed end-to-end gate (owner decisions, 31 October, 13 December and 14 December 2026). The version moves by minor: it adds behaviour.
- Changes since `melt/v0.2.0`:
  - Snapshots, restore and backup under `fastenv.accounts`: a snapshot belongs to the account of its database service, and only that account's client runs its tool jobs. A guarded job of another account is preceded by the snapshot the administrator asks of the database's account, and a failed job's account restores it there. `melt deploy restore` and `backup` run in the database's account. `volumes_of` within one account parses; across accounts it is refused naming both accounts.
  - ccsd-proxy credentials under `accounts: separate`: `ccsd --fastenv` is repeatable, each file names `account_uid`, and a bind is answered only through the server of the peer's account. A peer no file names is refused `NoAccountServer` (108), and an incarnation its own server does not hold is refused `NotInAccount` (109), each naming the peer UID. `melt deploy` no longer refuses `credentials: ccsd-proxy` under `accounts: separate`.

## melt/v0.2.0

- Commit: `898fac27615e722e1a5d2eabf2ecbfd6e43799bd` (chore(melt): melt crates move to 0.2.0), on the trunk. The melt crate version there is 0.2.0.
- Evidence tier: advisory. The tag is cut by hand with `git tag` by the planning session, without the sandboxed end-to-end gate (owner decisions, 31 October, 13 December and 14 December 2026). The version moves by minor: it adds behaviour.
- Changes since `melt/v0.1.1`:
  - Separate accounts on fastenv: `melt deploy` starts each account's native client under `fastenv run-enrolled`, as the account, so each client holds a token bound to its own process. Each `fastenv.accounts` entry names `wire_config` and `principal`, and `token_ccsd` in an entry is refused by name. Each account's record directory gets its mode before it is given to the account, so a multi-account deploy no longer fails on chmod. CCSD audits a broker refusal of another workload's UID under that UID.
  - Graph delta: `GraphDeltaConfig::prefer` defaults to `GRAPH_DELTA_PREFER` (`deltashowsharingchanges, hierarchicalsharing`) and is sent on every delta GET. `None` sends no Prefer, and `check()` refuses an empty or illegal value. `GraphDeltaSource::root_item_id` reads the drive root the feed leaves out.

## melt/v0.1.1

- Commit: `9e8da9ed2ecd07e6e1283941f17d8c3b45ed0b6d` (chore(melt): melt crates get their own version line, 0.1.1), on the trunk. The melt crate version there is 0.1.1.
- Evidence tier: advisory. The tag is cut by hand with `git tag` by the planning session, without the sandboxed end-to-end gate (owner decisions, 31 October and 13 December 2026). It is the melt pin of the carbonext 0.2.0 release.
- Changes since `melt/v0.1.0`:
  - Version: melt crates carry their own literal `version` line, 0.1.1, in place of the shared workspace version, and `melt new` writes `version = "0.1.1"` on every melt dependency line. ctl's release bump leaves `melt/` out (`docs/design/new.md`, "How the melt version moves").
  - Release tags: melt release tags are semver, `melt/vX.Y.Z`, equal to the melt crate version at the tagged commit. The date tags stay as legacy history, and `changelog_tags` checks every tag against its section.
  - Outside egress: `melt_http::OutsideEgress` sends each declared outside `host:port` through the workload's relay agent on its loopback listen port. `ClientBuilder::outside_egress` sets it, and a client with no map reads `MELT_OUTSIDE_EGRESS`, so oauth, melt-etl's fetcher and `InferenceClient` take it with no config change. An undeclared host is refused as `ClientError::EgressNotDeclared` before DNS. `melt deploy` refuses a key outside the workload's own `egress` list, and `melt deploy plan` prints each mapping.
  - Separate accounts on fastenv: `accounts: separate` with `provider: fastenv` runs one `fastenv serve` per workload account, and each native job and service names `account: <uid>`. `melt deploy`, `plan`, `status`, `stop` and `scheduler` start each account's native client as that account.
  - Snapshots: one snapshot label covers every database `snapshot: databases:` names. A restore checks every dump first and builds every database before it swaps any in.
  - Backups: a backup worker runs one backup at a time, so a window fired during a backup waits for it instead of failing on the snapshot tool's job.
  - CCSD on a deploy host: the scaffold's deploy guide ships and verifies CCSD's audit, so core's journal compacts on a melt-deployed host. No software seal is left: `melt dev` and the test fixtures start `ccsd` with a local `ccsd-seal-service`.

## melt/v0.1.0

- Commit: `a234bfc60de3588b7caff486f3f94583b0959935` (merge: melt-host-guide-uses-remote-operator-seal in batch 2026-12-12e), on the trunk. The melt crate version there is 0.1.0.
- Evidence tier: advisory. The tag is cut by hand with `git tag` by the planning session, without the sandboxed end-to-end gate (owner decisions, 31 October and 13 December 2026). It is the first semver melt release and the melt pin of the carbonext 0.1.0 release.
- Changes since `melt/v2026.11.06`:
  - Deploy: a deploy host holds no source and its configuration is immutable. `melt deploy` imports digest-pinned upstream images into a loopback node registry (`melt registry serve`), and `melt image extend` adds mount points to them. Deploy, stop, resume, restore and backup share one lock. `melt deploy stop` ends every native job, service and replica, clears dead held replicas, and names why a live replica stayed. Preflight runs fastenv's per-grant relay check. Services restart after a database restore. A refused replace restarts the previous spec before the report says rolled back.
  - Secrets and CCSD: `melt init-host` stores the KMS master keys in CCSD, keeps every prior key version, and takes a roles file. The scheduler takes its queue API keys, scaled secrets and fastenv deploy token from CCSD and renews its provider session. CCSD brokers and workloads can run under separate accounts. Telemetry reads go through a CCSD broker with a reader role.
  - Dev and scaffold: `melt dev run`, `up`, `hold` and `stop` bring up a whole native deployment on a private fastenv server with its own CCSD, and `melt dev scan`, `private-keys` and `check-clean` find and prove the leftovers. `melt new` writes a dev deployment runbook, and the scaffold runs each test once.
  - Web: signed static web bundles (`melt web-bundle sign`, through CCSD with a durable code-signing key) and `melt-web-host`, which serves only a verified bundle, forwards every `/api` path and sets nosniff, the CSP and optional no-transform.
  - Data, queue and inference: chunked encrypted content storage as an audited stream; melt-pg's pool closes idle and old connections; the master seed retries a deadlock; queue and flow error answers carry no internal text; a prompt step whose key is refused logs no sending record. melt-inference sends PNG images and office files, keeps provider error types, and folds ligatures in grounding. melt-http times out a stalled send and names a session refusal. Passkeys accept a localhost origin.
  - fastenv (native provider): relay pairs are reused, QUIC reaches a job, the relay window renews for a live service, revokes hold under races and a full disk, job state stays correct after a server death or a stop, output past the spool bound is kept, the host grant installs a prebuilt launcher, and the operator enrolls, grants, lists and stops incarnations. The rootless tier and the subordinate-uid mode are removed.
  - Tests: many melt and fastenv tests hold under host load, and native fault tests that the CI image cannot run are declared.

## melt/v2026.11.06

- Commit: `af2338f17fd4e91cd51053b06a6c64246f0e854a` (merge: fastenv-native-fault-control-restartable-server), on the trunk.
- Evidence tier: advisory. The tag was hand-cut with `git tag`. The sandboxed end-to-end gate was not run (owner decision, 31 October 2026). Native fastenv paths ran on a developer host with the host grant, never on a protected runner.
- Changes since `melt/v2026.11.05`:
  - Consumer CI: no consumer CI image is published (owner decision, 5 November 2026).
  - Inference: melt-inference links no database crate (`default-features = false` on melt-http, `Ctx::new`); a public per-request `InferenceClient::check`, per-provider document limits, and batch errors that name the item.
  - ETL: `fetch_item` fetches one item under the source's retry policy and byte cap.
  - Queue and workers: tasks carry `created_by` (inherited by `enqueue_for_task`) and a W3C `traceparent`; `create_schedule_in` and `set_schedule_enabled_in` write on the caller's transaction; the sweep can skip disabled people (`sweep_schedules_skipping`); workers export spans and logs through `worker.telemetry`, with no database crate.
  - HTTP and Postgres: `Router::routes()` lists routes with their permission tags; `melt_pg::ConnectOptions::from_config` reads the `MELT_DB_*` keys.
  - Deploy: `melt deploy` returns, and the scaling loop runs as `melt deploy scheduler`; plan preflights scaled services; every native workload declares `limits.disk_mb` and `limits.cpu_millis`; each scaled replica gets an enrolled certificate on a melt-cred lease socket, revoked when it stops.
  - Runbooks: an `operation` kind for one-environment operator actions, prod included; runbooks run remotely and reach a host only over ssh (owner decision, 5 November 2026).
  - fastenv (native provider, experimental): tcp readiness probes are a plain connect; a bounded QUIC datagram path across the relay; native `replace`; a real-server conformance harness with identity, network, volume, limits and inventory cases, and a restartable server with fault control.
  - Fixes: the host-Postgres guard passes again; a test daemon helper no longer leaks.

## melt/v2026.11.05

- Commit: `473981d98bbd511cc85fac4921711ea5af7145c5` (merge: melt-scheduled-backup-hosting-and-native), on the trunk.
- Evidence tier: advisory. The tag was hand-cut with `git tag`. The sandboxed end-to-end gate was not run (owner decision, 31 October 2026). Real fastenv server paths ran at fixture or unit tier only (`docs/design/deploy.md`).
- Changes since `melt/v2026.11.03`:
  - Scaffold and consumer CI: `melt new` backend-only apps, `--adopt`, a deploy spec, and a forgectl CI mode; a per-tag consumer CI image that resolves the app's melt crates offline; database tests in consumer CI through the docker API.
  - Auth and HTTP: browser session login, a single-use first passkey enrollment grant, the public `melt_test::webauthn::SoftAuthenticator`, JSON refusal bodies, named UI action authorization.
  - Data, queue and workers: enqueue and registry writes in the caller's transaction (audit outbox), app-defined queue API operations, a payload read from the API server for database-free workers, the schedule sweep, a melt-etl source with no Postgres, an HTTP API source.
  - Inference: the inference client, base64 PDF document blocks, a typed refusal result, a public model-server double, PDF text extraction.
  - Deploy: `melt deploy plan` dry run, bridge network and rolling replace, worker scaling, snapshot before migration, scheduled database backups (hosted and native), runbook kinds and a dev environment, credential leases on a local socket. Native provider (experimental, opt-in): the typical app profile, snapshot layout and run-once jobs, egress to an outside DNS host, a throwaway rootless fastenv server for tests.
  - Fixes: host Postgres scan false hits, the scheduler scale-from-zero flake, vendored chord pin drift.

## melt/v2026.11.03

- Commit: `a7ade13684579f5aca7bd4d5f0a122446f257c65` (merge: melt-runtime-native-default), on the trunk.
- Evidence tier: advisory. The tag was hand-cut with `git tag`. The sandboxed end-to-end gate was not run (owner decision, 31 October 2026).
- Changes: the first melt release tag. It covers every melt change merged to the trunk up to and including `melt-runtime-native-default`.
