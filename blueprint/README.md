# Superfield Blueprint

Superfield Blueprint is the home for the rules, examples, datasets, evaluations, models, and agent runtime that teach AI systems how to make sound software engineering decisions and serve those capabilities to harnesses and CLIs.

The existing rule catalog is source content for two related tracks:

- **LLM training:** prepare the rules and examples as training and evaluation data for a model that can understand, explain, and apply the blueprints in context.
- **Decision model:** prepare bounded questions and labeled outcomes for a model that returns structured decisions software can consume, in the style of [Jev AI](https://github.com/jev-ai). This is a product direction, not a commitment to Jev's implementation or API.

The YAML rules are the current source of truth. They are not yet a finished training dataset, and Blueprint does not yet contain a trained model.

<!-- SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) DOC: decision pending: drop "and Claude Code through an Anthropic Messages adapter" if decisions.md names no consumer for anthropic.ts. -->
The planned runtime will serve OpenCode through an OpenAI-compatible Chat Completions adapter and Claude Code through an Anthropic Messages adapter. Both feed one versioned agent core. The [client compatibility contract](docs/client-compatibility.md) records the required endpoints and the tests still needed before either client is supported.

Blueprint lives at `blueprint/` in the Superfield monorepo. Its work is in the monorepo's forgectl plan, in the `blueprint` group. Agents start at [AGENTS.md](AGENTS.md). Blueprint is proprietary. Its rule text, rules, examples, and data structures are training data for Superfield's fine-tuned model. They are never disclosed, published, or released. See [LICENSE](LICENSE).

## Start here

- [Scope](docs/scope.md): purpose, deliverables, boundaries, and open decisions.
- [Plan](docs/plan.md): sequenced work and completion criteria.
- [Research program](docs/research-program.md): ranked model architectures and the experiments that will compare them.
- [Source inventory](docs/source-inventory.md): current catalog, provenance, and data-use gaps.
- [Task contracts](docs/task-contracts.md): initial labeled tasks for guidance and typed decisions.
- [Client compatibility](docs/client-compatibility.md): OpenCode and Claude Code protocols, configuration, and conformance gates.
- [Rule source export format](docs/dataset-format.md): reproducible rule records and provenance manifest.
- [Deterministic evaluator](docs/deterministic-evaluator.md): machine-checkable rules run on a snapshot, with pilot scenarios and a lexical baseline.
- [`rules/blueprints/`](rules/blueprints/): general principles, patterns, threats, and checks.
- [`rules/implementations/`](rules/implementations/): language specific implementations of blueprint rules.
- [`rules/graph.yaml`](rules/graph.yaml): generated index of rule relationships.
- [`examples/`](examples/): reference workflows and templates.

## Existing tools

`generate_graph.ts`, `generate_changelog.ts`, `validate_rules.ts`, `export_rule_records.ts`, and `evaluate_rules.ts` support the current rule catalog and its source export. They run with bun after `bun install --frozen-lockfile` in this directory. `web/serve.ts` serves the rule graph viewer in `web/`. Labeled dataset, model, and agent runtime workflows will be added as the plan progresses.

## CI

CI runs through forgectl and flowd only. The monorepo's `.forgectl.yaml` runs the `blueprint` profile (`scripts/ci-gates.sh blueprint`) for a diff under `blueprint/` only, and `blueprint/ci/gates.sh` is a step of every mode: rule validation, the unit tests under `tests/` (retired terms, rule paths, the deterministic evaluator), and the graph drift check, in the monorepo CI image run as a non-root uid with no nested containers. There are no GitHub Actions.
