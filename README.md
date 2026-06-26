# Superfield Studio

A system for producing, experimenting on, and grading business applications built by agents.

Most business apps share the same shape — entities, lists, forms, actions, roles. Their quality comes from the design system, not bespoke code. Superfield Studio lets agents generate, vary, and be automatically graded on these apps at agent speed.

## Two deliverables

1. **The Application Fabric** — a no-build, server-driven UI runtime. Agents emit a declarative *domain spec* (entities, views, forms, actions, roles) as data, never application code. The fabric renders it through a vetted design system: on-design and accessible by construction, bounded to a safe vocabulary, the same spec driving desktop and mobile surfaces, and rendering cached content offline. The server stays the sole authority boundary.

2. **The Studio Harness & Evaluation** — a long-lived headless-browser harness that runs many variants in parallel and an eval layer that drives them and grades each on two independent axes — quality and completeness — backed by executed evidence, never appearance.

The Operator Console is itself built on the Fabric and graded by the Harness.

**Baseline:** a collaborative Markdown editor. **Flagship eval:** one agent adds a navigation surface; a second agent operates it.

## Docs

- [`docs/whitepaper.md`](docs/whitepaper.md) — motivation and architecture argument
- [`docs/prd.md`](docs/prd.md) — product requirements
- [`docs/architecture.md`](docs/architecture.md) — technical decisions
