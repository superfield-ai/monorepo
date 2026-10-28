# melt dev loop

Instructions for an autonomous agent working through `docs/engineering-plan.md`. Each iteration does one slice of work and commits it. The loop never stops to ask a question.

## One iteration

1. Read `docs/engineering-plan.md` section 10 (progress), `docs/blockers.md`, and `git log --oneline -10`.
2. Pick the next slice. Follow the milestone order in section 5 of the plan. Inside a milestone, take the first exit-criteria rule that is not yet met. A slice is one crate feature that fits in one commit, such as "role pools" or "graph tables migration".
3. Write the design note first if the crate has none: `docs/design/<crate>.md`, one page, enough for another agent to rewrite the crate.
4. Write tests before or with the code. Use real dependencies. Postgres tests use the throwaway container helper. No mocks.
5. Implement. Apply the buy-versus-build procedure in `docs/engineering-strategy.md` section 3 before you add a dependency or write code a library could cover. The first step that answers decides. Every external crate gets a line in `docs/deps.md` that names the deciding step. Record each build a library could have covered in `docs/decisions.md`, with the step that decided it.
6. Run `scripts/verify.sh`. It runs format check, clippy with `-D warnings`, the ledger check, and every test, and stops with a non-zero exit on the first failure. Commit only after it prints `verify: OK`. Do not hand-assemble this chain and do not pipe it through `grep` or `tail`: that hid a clippy failure twice, and each time a fix-up commit followed. Postgres tests start a throwaway container through `melt_runtime::testpg` on melt-runtime's own launcher, with no Docker CLI (`docs/decisions.md`, 2026-10-12), and fail loudly when the launcher is not usable on the host (`docs/design/runtime.md`, "Host requirements"). There is no skip switch. If the launcher is unusable, that is a blocker: write it to `docs/blockers.md` and work on slices that need no database.
7. Update `docs/blueprint/conformance.yaml` for every rule the slice satisfies. Set `framework`, `scaffold`, `lint`, `app`, `deviation`, or `n/a`. A `deviation` or `n/a` entry needs a note. Run `cargo run -p melt-cli -- check`.
8. Append one line to section 10 of the plan. Update the README status line.
9. Commit with a message that says what and why. End it with the attribution line from the session. Do not push.
10. Schedule the next iteration.

## Deciding without asking

- The plan's stated default wins. If the plan is silent, choose the option the buy-versus-build procedure gives that also satisfies the blueprint domain rule.
- Record every non-obvious choice in `docs/decisions.md`: date, choice, alternatives, reason. Do this in the same commit.
- If a blueprint rule conflicts with the plan, use the reading in plan section 8. If that table is silent, add a row.
- Never wait on a human. Never ask a question.

## Blockers

A blocker is something the loop cannot finish alone: a missing credential, an external account, hardware, or a choice that only the owner can make and that changes the direction of the project.

- Write it to `docs/blockers.md` with the slice, what was tried, and what is needed.
- Skip that slice and take the next one.
- If a slice fails three iterations in a row, treat it as a blocker.
- If every remaining slice is blocked, stop the loop and say so in one message.

## Limits

- Work only on melt's own directory in the monorepo. Do not edit sibling products (ccsd, fastenv, wham, and the rest) from a melt feature. ctl and blueprint are sibling products here too. A gap in a sibling is filed as a feature in that product's plan group. A change that needs melt and a sibling together is one feature. Melt links only the Superfield libraries that `scripts/product-deps.toml` allows.
- Do not push, force anything, delete branches, or rewrite history.
- Never rewrite cryptography, TLS, or the kernel. Use the exception crates.
- Never put a secret in a file, a log, argv, or a commit.
- Clean up every container the tests start.
- Test containers are throwaway containers on melt-runtime's launcher with a random port on 127.0.0.1. No test uses the Docker CLI (`docs/decisions.md`, 2026-10-12).
- Stop the loop when all milestones M0 to M11 have met their exit criteria and `melt check --strict` passes.

## Order of work

Follows section 5 of the plan. Current queue, in order:

1. M1: TLS for `melt-pg`, role pools, `melt-runtime` ephemeral Postgres, `melt-data` (graph tables, registry, JSON Schema validation, migrator, audit-first reads).
2. M3 and M2 in parallel order: `melt-http`, `melt-telemetry`, then `melt-cred`.
3. M4: `melt-auth`.
4. M5, M6, M8 in any order.
5. M7, then M9, then M10, then M12 (runbooks, `docs/design/runbooks.md`).
6. M11: close the ledger.

## Commit only on a passing gate, in the same command
Run `./scripts/verify.sh > log; rc=$?` and commit only `if [ $rc -eq 0 ]`. Never chain the commit after a pipe to `tail`, `grep`, or `head`, because the pipe hides the failure. Iteration 25 committed a red gate this way, and a flaky test (random ciphertext containing the digits 36) was the cause.
