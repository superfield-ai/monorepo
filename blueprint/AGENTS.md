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
- `rules/graph.yaml` is generated. Run `python3 generate_graph.py` after any
  rule change and commit the result.
- `retired_terms.yaml` lists words normative rule text must not use.
- `rule_paths.py` fails when an architecture rule fixes a directory path that a
  rule linked with `rel: implements` contradicts with its own paths. It is
  check 9 of `validate_rules.py`.
- `evaluate_rules.py` runs the machine-checkable checks on a snapshot. See
  [docs/deterministic-evaluator.md](docs/deterministic-evaluator.md).

## CI

- `bash ci/gates.sh` runs rule validation (including the rule path check), the
  unit tests, and the graph drift check. It is a step of every mode of the root's
  `scripts/ci-gates.sh`.
- A diff under `blueprint/` only runs the `blueprint` CI profile ("The
  Blueprint lane" in section 4 of the root's `docs/engineering-strategy.md`).

## Licensing

Blueprint is proprietary, like `platform/` (owner decision, 24 October 2026). Its rule text, rules, and data structures are training data for Superfield's fine-tuned model, so they are never disclosed, published, or released.
See [LICENSE](LICENSE) and the root's `LICENSE.md`. Open products in this
repository may cite Blueprint rule IDs. They must not copy Blueprint rule text.
