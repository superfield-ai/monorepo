# Source inventory

Snapshot: 2026-11-02. Counts come from parsing the files in Blueprint; they are not estimates of usable training examples.

## Canonical and supporting material

| Source | Current contents | Intended dataset role |
| --- | --- | --- |
| `rules/blueprints/*.yaml` | 15 files, 1,046 rules | Canonical, stack-independent rule records. |
| `rules/implementations/rs/*.yaml` | 12 files, 258 rules | Rust implementation records. `state-machine-rs.yaml` is also the orchestrator definition. Its `rules` list holds IMPL-SM-RS-001 to -010 for the state kinds and hard gates. |
| `rules/implementations/ts/*.yaml` | 10 files, 297 rules | TypeScript implementation records. |
| `rules/graph.yaml` | Generated index for 1,601 rule nodes and their edges | Derived lookup and provenance aid; do not count as independent examples. |
| `rules/changelog.yaml` | Rule change history | Version and deprecation context; not an answer label by itself. |
| `examples/` | Workflow YAML, CI templates, hooks, and PR template | Candidate scenarios and artifacts after review; examples may restate rules and must be grouped with their source family during splitting. |
| `development/` and `docs/technical/` | Interview, state-machine, and UX working documents | Context only until each document's authority and currency are reviewed. |

The 1,601 rules comprise 148 threats, 161 principles, 191 design patterns, 35 architectures, 369 checklists, 144 antipatterns, and 553 implementation records. Six rules are marked deprecated. Rule links include `depends_on`, `mitigates`, `refines`, `verifies`, `contradicts`, `implements`, `violates`, and `triggers`.

The validator checks YAML parsing, duplicate hashes and numbers, link targets, and agreement between the rule sources and generated graph. After making its path repository-relative, `bun validate_rules.ts` passes all nine checks, including the rule record format check. It does not yet verify semantic correctness, source rights, label quality, or training split leakage. `rules/implementations/rs/state-machine-rs.yaml` carries both rule records (its `rules` list) and the orchestrator definition (its other top-level keys); exporters read only the `rules` list.

## Imported sources

| Source | Commit | Rules | Rights |
| --- | --- | --- | --- |
| `silex-ai/carbonext-web`, the static web front end of the Carbonext product (clone read at `~/tmp/research/carbonext-web`) | `c6a87598` | `rules/blueprints/web.yaml` (domain WEB): 146 rules, being 18 threats, 35 principles, 45 design patterns, 3 architectures, 20 checklists, and 25 antipatterns. `rules/implementations/ts/web-ts.yaml` (domain IMPL-WEB): 45 implementation records. Changelog version 31. | The owner stated on 2 November 2026 that `silex-ai` is the owner's private organisation. |

The WEB rules come from that repository's `docs/architecture.md`, `requirements.md`, `specification.md`, `testing.md`, `engineering-handbook.md`, `code-review-guide.md`, and `stack-experiments.md`. Its `docs/archive/` and `docs/code-reviews/` were read as context only, as the source of the rejected designs the antipatterns record. Product-specific content, the per-row status of its specification, and its dated experiment measurements were not imported. Rule text names neither the product nor the organisation.

## Provenance and use policy

Each exported rule record should retain its source path, Git revision, rule number and hash, domain, type, description, links, and deprecation flag. The export should distinguish canonical rules from derived graph nodes and examples so duplicated content does not cross train and evaluation splits.

`blueprint/LICENSE` marks Blueprint as proprietary (owner decision, 24 October 2026). The rules and data here are training data for Superfield's fine-tuned model and are never disclosed or published. Ownership and permission to train on and redistribute each source must be documented before releasing a dataset or weights derived from it. Until then, use repository content only for internal inventory and evaluation design. External examples and model-generated labels require their own recorded source and usage rights before entering a training set. This is a data handling gate, not a conclusion about the repository's legal status.

## Known gaps and next checks

1. Review the authority and currency of working documents and examples; exclude stale references from gold labels.
2. Identify the source family for each example and construct split groups that keep near-duplicates together.
3. Record rights decisions for repository content and any outside sources.
4. Add schema checks that reject malformed rule records and ensure a dataset exporter skips non-rule YAML explicitly.
5. Re-run the inventory at a pinned Git revision when the first dataset manifest is produced.
