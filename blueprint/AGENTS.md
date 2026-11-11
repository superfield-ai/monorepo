# Working in blueprint/

Blueprint is a product of the Superfield monorepo since 23 October 2026. The
repository root's `AGENTS.md` and `docs/engineering-strategy.md` win where they
differ from this file. Paths here are relative to `blueprint/` unless they begin
at the repository root.

## Start here

- Run `forgectl show-plan` from the repository root. Blueprint's work is in the
  monorepo's plan, in the `blueprint` group. Its own plan was merged and
  archived on 24 October 2026 (`blueprint-import-plan-store`).
- A change to Blueprint is a feature in that plan. There are no GitHub Issues
  and no pull requests.
- Read [README.md](README.md) and [docs/scope.md](docs/scope.md) for what
  Blueprint holds and what it does not.

## Rules

- `rules/blueprints/` holds the general rules. `rules/implementations/` holds
  the language-specific ones. Each rule keeps its number and hash.
- The tools are TypeScript files run with bun (`bun validate_rules.ts`). Run
  `bun install --frozen-lockfile` here once: their one dependency, `yaml`, is
  pinned in `bun.lock`. See [docs/decisions.md](docs/decisions.md).
- `rules/graph.yaml` is generated. Run `bun generate_graph.ts` after any
  rule change and commit the result.
- `retired_terms.yaml` lists words normative rule text must not use.
- `rule_paths.ts` fails when an architecture rule fixes a directory path that a
  rule linked with `rel: implements` contradicts with its own paths. It is
  check 9 of `validate_rules.ts`.
- `evaluate_rules.ts` runs the machine-checkable checks on a snapshot. See
  [docs/deterministic-evaluator.md](docs/deterministic-evaluator.md).
- `evaluate_baselines.ts` runs the baselines and a candidate on the reviewed
  pilot set and decides promotion. See "Evaluation harness" and "Frozen
  thresholds" in [docs/research-program.md](docs/research-program.md). Never
  edit `evaluation/thresholds.json` without a new freeze recorded there.
<!-- SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) DOC: decision pending: drop "and Claude Code" if decisions.md names no consumer for anthropic.ts. -->
- `engine/serve.ts` serves the Blueprint engine to OpenCode and Claude Code.
  `engine/client_conformance.ts` runs the installed CLIs against it and writes
  the evidence `evaluate_baselines.ts --agent-evidence` reads. See "Engine
  baseline" in [docs/research-program.md](docs/research-program.md) and
  [docs/client-compatibility.md](docs/client-compatibility.md). Rerun the
  conformance run after any change under `engine/` and commit its evidence.

## CI

- `bash ci/gates.sh` runs rule validation (including the rule path check), the
  unit tests (`bun test ./tests`), and the graph drift check. The unit tests
  include `tests/parity.test.ts`, which holds the tools to the output of the
  retired Python tools. A skipped test fails the gate. It is a step of every mode of the root's
  `scripts/ci-gates.sh`.
- A diff under `blueprint/` only runs the `blueprint` CI profile ("The
  Blueprint lane" in section 4 of the root's `docs/engineering-strategy.md`).

## Licensing

Blueprint is proprietary, like `platform/` (owner decision, 24 October 2026). Its rule text, rules, and data structures are training data for Superfield's fine-tuned model, so they are never disclosed, published, or released.
See [LICENSE](LICENSE) and the root's `LICENSE.md`. Open products in this
repository may cite Blueprint rule IDs. They must not copy Blueprint rule text.
