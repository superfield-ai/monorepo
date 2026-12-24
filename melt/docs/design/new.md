# melt new

`melt new <name> [--backend-only] [--host-dir <dir>] [--melt-git <url>] [--melt-rev <sha> | --melt-tag <tag>]` writes an app outside the monorepo.

`melt new --adopt <dir> [--name <name>] [--backend-only] [--host-dir <dir>] [melt source flags]` adds the scaffold to an existing directory.

## Backend only

`--backend-only` drops `crates/web`. The workspace members, `docs/architecture.md`, and `rust-toolchain.toml` then name no browser crate and no wasm32 target. The architecture lints pass on the result, since `check_isolation` skips a missing `crates/web`.

## Adopt

`--adopt <dir>` writes each scaffold path that is missing from `<dir>`. It never changes an existing path. It prints the paths it left alone under a `skipped:` heading. It does not merge or rewrite an existing `Cargo.toml`, `docs/prd.md`, or `docs/architecture.md`. A second run over the same tree changes nothing and skips every path.

- The app name is `--name`, or else the directory's own name, so `.` and a trailing slash both resolve. A name that fails the name rule exits 2 and writes nothing.
- `--name` without `--adopt` exits 2. A positional name together with `--adopt` exits 2.
- A missing directory or a file path exits 2.
- Adopt writes no `Cargo.lock`, because the repo may already pin its own. Its last line tells the user to run `cargo generate-lockfile`.

`new::scaffold_paths` lists every path the scaffold writes. `melt-cli/tests/golden/scaffold-paths.txt` holds the default list. A test fails when the scaffold and the golden file differ.

## Pinning

Every melt dependency line names a git source, an exact `rev` or `tag`, and the melt crate `version` (`MELT_VERSION` in `melt-cli/src/new.rs`), so `cargo deny` does not read the git line as a wildcard. A branch is never written. With no pin flag the default is `tag = "<DEFAULT_MELT_TAG>"`, the newest melt release tag `melt/vX.Y.Z`, set in `melt-cli/src/new.rs`. `--melt-tag <tag>` or `--melt-rev <sha>` pins another tag or an exact commit. A test fails when the default tag does not resolve to a commit or is not an ancestor of the trunk. A missing git or tag fails it too. The one exception is the pending release: before its tag is pushed, the default may name the newest `melt/CHANGELOG.md` section, a `melt/vX.Y.Z` tag whose section names a full commit sha on the trunk.

Melt release tags are semver, `melt/vX.Y.Z`, where X.Y.Z equals the melt crate version at the tagged commit (owner decision, 13 December 2026, `docs/decisions.md`). The first is `melt/v0.1.0`, at `a234bfc60de3588b7caff486f3f94583b0959935`. `melt/v0.1.1`, at `9e8da9ed2ecd07e6e1283941f17d8c3b45ed0b6d`, is the melt pin of carbonext 0.2.0 (owner decision, 13 December 2026). `melt/v0.2.0` is at `898fac27615e722e1a5d2eabf2ecbfd6e43799bd` (owner decision, 14 December 2026). `melt/v0.3.0` is at `774d83bf570edcfc55f4df2d1d58c2f76c9a49bb` (owner decision, 14 December 2026). `melt/v0.4.0` is at `9b7b260e828d02f28d55723f16bc15172952cb7f` (owner decision, 15 December 2026). `melt/v0.4.1` is at `17fc9aae4e6fbb86e4939373209ef7f778982bf1` (owner decision, 15 December 2026). `melt/v0.4.2` is at `efb2ad3a1949c00c5d80c99259c7fe828ffe1614` (owner decision, 16 December 2026). `melt/v0.5.0` is at `f5fb2e6ca534885601dcd0e6af965ebf203e18d3` (owner decision, 17 December 2026). The newest is `melt/v0.6.0`, at `ac1c5e2f39f4bc9c6effe3045d4eb17e9fe8324a` (owner decision, 23 December 2026). The three date tags `melt/v2026.11.03`, `melt/v2026.11.05` and `melt/v2026.11.06` are legacy tags: they stay as history, and no new date tag is cut. A date tag sorts above `melt/v0.1.0` by semver, so no tool picks the newest melt tag by sorting. `DEFAULT_MELT_TAG` names it.

Every `melt/v*` tag has a section in `melt/CHANGELOG.md` that names its commit, its evidence tier, and what changed. A test fails when a tag has no section, a section names no tag, a tag is neither form, a semver tag's X.Y.Z differs from the melt crate version at its commit, or a tag sits on another commit than its section names. Only the newest section may wait for its tag, as the pending release above. To cut a release, add its section naming a trunk commit and move `DEFAULT_MELT_TAG` to it in one change, then push the tag on that commit. No consumer CI image is published for a tag (owner decision, 5 November 2026, `docs/decisions.md`). The first tag, `melt/v2026.11.03`, was cut by hand without the sandboxed gate, so its evidence tier is advisory.

How the melt version moves. Through `melt/v0.1.0` melt crates inherited `version` from the monorepo's `[workspace.package]` (root `Cargo.toml`), which ccsd, anomaly and the shared component crates under `crates/` inherit too, so a melt release could not move it alone. `melt/v0.1.0` needed no version change: every melt crate is 0.1.0 at its commit. Since `melt/v0.1.1` melt crates have their own version line (owner decision, 13 December 2026, `docs/decisions.md`): each melt crate manifest under `melt/` writes a literal `version`, moved together for a melt release, by minor for added behaviour and by patch for fixes only, as ctl's crates do (`ctl/AGENTS.md`, the release cycle). While Melt is 0.x, a removed public item also moves the minor version. An exact pin between melt crates (`version = "=X.Y.Z"`) moves with it. The same change moves `MELT_VERSION` in `melt-cli/src/new.rs`, the version every scaffolded melt dependency line names. ctl's version bump (`ctl/AGENTS.md`, the release cycle, step 1) runs from `ctl/` and leaves `melt/` out, or a ctl release would move melt's version.

## The CI image

`--ci forgectl` writes `ci.image` into `.forgectl.yaml`: the Melt consumer CI image recorded for the pinned tag in `consumer-ci.md`. A rev pin, or a tag with no recorded image, gets no `ci.image`, a comment naming `consumer-ci.md`, and a warning from `melt new`. The image holds the toolchain, yq, cargo-deny, the melt CLI at the tag and a cargo cache of the tag's melt sources, so the app's gate runs with no network. It also writes `ci.capabilities: ['docker_api']` and `ci.oci_registry.images` for the images testpg pins, read from its constants (`consumer-ci.md`, "Database tests").

## The CI gate

Feature `melt-scaffold-runs-each-test-once`. A forgectl-mode app's `scripts/ci-gates.sh` and a GitHub-mode app's `rust-*.yml` workflows run the same cargo commands. Each test runs once.

- The unit check runs `cargo test --workspace --lib --bins`: every lib and bin unit test.
- The integration check runs `cargo test --workspace --test '*'`: only the integration test targets. It never runs `--tests`, because `--tests` also runs every lib and bin unit test, so each unit test ran twice in every app before this feature.
- `cargo test --test '*'` exits 101 when no target matches, and a new app has no integration test target. So the integration step first reads `cargo metadata --no-deps`. With no target of kind `test` it prints that it has nothing to run and passes. In forgectl mode the gate still fails when the unit and integration steps executed no test at all.
- Doc tests run in neither step, as before.
- Every `rust-*.yml` has a `concurrency` block. A newer push to a pull request cancels the older run of that workflow. A push to the trunk, a merge group and a dispatch key on their own run id, so they never cancel each other.
- `melt doctor` checks the two new commands in a forgectl-mode gate. An adopted gate that still runs `cargo test --workspace --tests` gets a warning that it reruns every unit test, not an error.

What stays, and why:

- The gate's `cargo build` step and `rust-build.yml` stay. The `build` check is one of the nine required checks the Blueprint process rules name, so dropping it is a Blueprint change. In the forgectl gate the steps run in one target directory, so `cargo test` reuses what `cargo build` compiled, and the step costs little. In GitHub mode each workflow compiles cold, and that cost stays until an app has a shared compile store.
- A trunk push still reruns the checks the merge group ran on the same tree. The owner turned on result reuse on an identical tree for the monorepo's own gate on 11 December 2026 (`docs/engineering-strategy.md`, "Result reuse on an identical tree is on"). A scaffolded app's workflows have no proof store yet, so that reuse is a later feature.

Evidence: `melt-cli/tests/scaffold_tests_run_once.rs` reads the unit and integration steps from the templates, runs them with real cargo on a fixture with a lib, a bin and an integration test, and checks that each test runs once and in its own step. It runs the old `--lib` then `--tests` pair as its defeat run. A second fixture has no integration target and passes the integration step. `new::tests::every_rust_workflow_cancels_only_a_superseded_pull_request_run` pins the concurrency block.

## The host dir

Feature `melt-new-spec-system-paths`. Superfield needs no admin setup (`docs/engineering-strategy.md`, owner rule of 13 October 2026). So every host path of the serving host and the build host that `melt new` writes starts with one directory the operator owns, called the host dir here.

- `--host-dir <dir>` names it. Without it the host dir is `$HOME/.local/state/melt/<app>`, resolved when `melt new` runs. A host whose serving account has another home passes `--host-dir` when it scaffolds.
- A relative `--host-dir` exits 2. So does a `HOME` that is unset or relative when there is no `--host-dir`.
- A Unix socket path holds at most 107 bytes. The longest socket the scaffold names is `<host dir>/ccsd/pg/init-superfield_analytics/.s.PGSQL.5432`, 48 bytes longer than the host dir. So the host dir holds at most 59 bytes, and `melt new` exits 2 naming that path before it writes any file. With the default, a long home leaves less room for the app name.
- The path is written into the specs, the guide and the runbook as it is, with no quoting. So it may hold only letters, digits and `/ . _ - + @`. `melt new` exits 2 on any other character, and on `/` itself, before it writes any file. The default from `HOME` is held to the same rule.

| Under the host dir | Holds |
| --- | --- |
| `melt/` | the runtime root of both deploy specs |
| `ccsd/` | CCSD's socket, store, role records (`state/`), policy, audit directory, seal socket and broker sockets |
| `images/<app>-<image>` | the image layouts |
| `host/` | what `melt init-host --out` writes |
| `secrets/worker.cred` | the worker's API credential |
| `dev/` | the dev run's image layout, run root and runbook state |

The guide's first step makes the directories, mode 0700. `deploy/cred.yaml` puts its host paths under the host dir by the same table. Three paths the guide puts under a home directory stay where they are: the control host's seal directory `$HOME/ccsd-seal/<app>`, the dev runbook key `$HOME/.config/<app>/dev-runbook.keys` and the leak check root `$HOME/tmp/melt-dev-<app>`. Paths inside a job are not host paths, and only the root tier reads the `cgroup:` lines.

## The deploy spec

Feature `melt-new-deploy-spec-scaffold`. Every app gets two deploy specs, two CCSD settings files and a guide. Templates: `melt-cli/templates/deploy.yaml`, `deploy-database.yaml`, `cred.yaml`, `cred-seal.yaml` and `deploy-guide.md`.

- `deploy/deploy.yaml` is the whole release. Its `after` edges fix the order: the `initdb` job, then the `postgres` service, then the `schema` job, then `server`, then `worker`. The schema job runs `melt migrate schema` as the admin role. The worker talks to the server API only and holds no database setting.
- `deploy/database.yaml` is the database alone, step 1 of the first deploy. Its `initdb` and `postgres` entries are the same as the full spec's, so the full deploy leaves the database alone.
- `deploy/cred.yaml` holds the CCSD settings of the serving host (feature `melt-new-deploy-guide-uses-melt-cred`; `docs/design/deploy.md`, "Project settings for `melt cred`"). Its paths are under `<host dir>/ccsd/`. Its `start` list names `audit-sink`, `audit-verifier` and `core`, in that order, with only the flags that have no settings key. `core` gets the operator as `--responder`, because CCSD opens a store that an unclean stop left only with one. It gets `--audit-shipper` and `--receipt-issuer-key`, so that its journal compacts.
- `deploy/cred-seal.yaml` holds the settings of the control host, which starts `seal-service` alone. Its paths are under the control host's `$HOME/ccsd-seal/<app>`.
- A value of either file that only the host knows starts with `FILL-IN-`: the operator's UID, the control host's home directory, the seal service's public key, the verifier's key ID and the receipt issuer key. `melt cred` refuses one in a UID, a key or a path of the file. `melt init-host --cred-only` refuses one in any value, the `args` of a role included, before it makes a directory or starts a role. Each exits 2 and names the key, or the role and its flag. Both files are written in every CI mode and with `--backend-only`, and `--adopt` leaves an existing one unchanged.
- `docs/deploy.md` is the first deploy end to end, with shipped commands only: build the images on a development or control host, check each copied image on the serving host with `melt image verify`, fill the settings files, start the seal service on the control host and CCSD on the serving host with `melt init-host --cred-only`, import the admin password with `melt cred ctl vault import`, apply the CCSD policy, start the admin role's health broker, deploy the database, run `melt init-host` through the admin role's brokers, start the workloads' brokers, which binds and keeps their sessions, write the worker credential, deploy the whole release. `melt init-host` is a host command, so it is a step of the guide, not of a spec. Each host installs `melt` and no other program, and every CCSD command of the guide is a `melt cred` command with no socket flag. The guide's commands run from the app's directory, where `deploy/cred.yaml` is found.
- No secret value is in a spec. Every secret is a host file path, mounted at `/run/secrets/<name>` and named by a `_FILE` variable. A database password is not a file: the schema job and the server each name a `database` block, and `melt deploy` gives each its own CCSD Postgres broker endpoint (`docs/design/deploy.md`, "Database passwords"). The Postgres server's own admin password is no file either (feature `ccsd-ctl-imports-admin-password`): `initdb` names `scram_verifier` for the CCSD entry `/melt/db/postgres` at `<host dir>/ccsd/core.sock`, with the `destination` `127.0.0.1:5432` that the guide's CCSD policy limits the admin rule to, and the `postgres` health check names `broker`, the admin role's broker endpoint `<host dir>/ccsd/pg/health`. No workload of either spec mounts a password file.
- The guide stores the role passwords with `melt init-host --owner-uid ... --admin-broker ...`, which takes CCSD's socket from `deploy/cred.yaml`, reaches Postgres only through the admin role's brokers, one per database, and reads no admin password. Before it, the guide imports the admin password with `melt cred ctl vault import` (`docs/decisions.md`, 2026-11-07, `ccsd-ctl-imports-admin-password`). It applies the CCSD policy with `melt cred ctl policy apply`, and starts every broker, the admin ones and each workload's, under `melt cred ctl session keep`, which binds its session and keeps it alive while CCSD's bounded journal has room (features `ccsd-operator-cli` and `ccsd-hand-bound-db-session-renewal`, `docs/design/deploy.md`, "Keeping a hand-bound session"). Its steps are the one-account model, the default for every host since the owner decision of 15 December 2026 (`docs/decisions.md`; fastenv provides the main isolation, and separate accounts are an opt-in): an ordinary user owns every session and password and puts their own `uid:gid` on each `user:` line. It states the risk the owner accepted, that a taken-over workload could ask CCSD for a database password. It states the wider one too: the shared account is CCSD's administrator, so a taken-over workload could change the policy, replace stored secrets, bind sessions and get any secret released to that account (read in code, not run). The shared account also owns CCSD's vault and its key file, so a process that can read those files can read every stored secret (read in docs, not run). The owner accepted this wider risk on 3 December 2026 for carbonext staging and for development hosts, and lifted that limit on 15 December 2026 (`docs/design/deploy.md`, "Operator order for a new host", "The one-account model"). The guide says that the scaffold's specs run on the unprivileged tier, which does not keep a workload away from CCSD's socket, and that workloads that serve real data run on `provider: fastenv`. Its first step makes the directories its specs and steps use, under the host dir, with no administrator. It says what the lower-security opt-in can do today: it is named in a spec and refused by `melt deploy`.
- The Limits of `docs/design/deploy.md` hold: every workload is on the host network, and every address is 127.0.0.1 on one host.
- The app images carry a 64-zero placeholder digest until the operator builds them. The Postgres image is the one `testpg` pins.

Evidence: the `new::` unit tests of `melt-cli` parse the generated spec with `deploy::Spec::parse`, derive its order, and check its secrets, its `database` blocks and network. A defeat test removes each `after` edge in turn and expects the order check to fail. `melt-cli/tests/new_cred_settings.rs` runs the guide's step 1 and its policy with the real `melt`, on one host with a link in place of the ssh forward. `ccsd/crates/core/tests/session_keep_process.rs` runs the guide's CCSD and broker commands with a stand-in `melt` that starts CCSD's own programs from the same settings files. No `melt deploy` of the scaffold's spec ran against a host.

## The dev deployment runbook

Feature `melt-new-deployment-runbook`. Every app gets three more files, with every CI mode and with `--backend-only`. They bring the server up on one developer host through `melt dev up` (`docs/design/runbooks.md`, "Runbook kinds"; `docs/design/deploy.md`, "Dev runs: `melt dev`").

- `runbooks/deployment-dev.yaml` is the deployment runbook on `env:dev`. Its four steps run `melt image verify`, `melt dev check`, `melt dev up` and `melt dev status`.
- `deploy/dev.yaml` is the spec of the dev run, from the template `deploy-dev.yaml`. It names `provider: fastenv` and one service, `server`, from the layout `<host dir>/dev/layouts/server`, with an http health check on port 8080 at `/health`. It has no database and no CCSD path, because a dev run starts no CCSD. Its image digest is the 64-zero placeholder.
- `deploy/dev.relay.json` is the run's relay table, from `deploy-dev.relay.json`. `api` is the ingress, 127.0.0.1:18080 on the host to the server's port 8080. `server-health` is the health endpoint on that port, scoped to `/health`. The server refuses a readiness probe with no health endpoint (`crates/fastenv/docs/service-seam.md`).

`--adopt` leaves each of the three unchanged when it is there. `docs/deploy.md`, "A dev deployment", is the operator's part. The run root, `<host dir>/dev/run`, must fit the 77 bytes `melt dev up` takes. A host dir of at most 59 bytes keeps it within that.

## What the app gets

- A self-contained workspace with `publish = false` and `unsafe_code = "forbid"` for every crate.
- A `deny.toml` that allows crates.io and the one melt git source. The app's own crates are `publish = false` and carry no license, so `[licenses.private]` skips them.
- A `Cargo.lock`, written by `cargo generate-lockfile`, so `cargo build --locked` works on the first build. If cargo is missing or the network is down, `melt new` warns and the step is run by hand.

## Limit

Melt crates inherit version, edition, license and repository from the monorepo root. They resolve only as git or path dependencies of a full checkout. A copied subdirectory or a registry package does not work.
