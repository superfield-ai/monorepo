# Working in Platform

Read the root [AGENTS.md](../AGENTS.md) first. It explains the workctl and forgectl loop: `workctl work` develops a feature, and `forgectl` checks and merges it. Then read [docs/engineering-strategy.md](../docs/engineering-strategy.md) and Platform's canonical documents in [docs/](docs): `prd.md`, `onboarding.md`, `billing.md`, `architecture.md`, and `ui-scheme.md`.

- Platform work sits in the `platform` group and the stage groups `stage-2-onboarding` to `stage-6-expert-model` of the monorepo plan.
- Platform is Melt's first customer. Reusable application behaviour is a feature under the `melt` group. A change that needs Melt and Platform together is one feature and one merge.
- A gap in another product is a feature under that product's group. Never copy a sibling's stub to make a milestone green.
- Keep `bash platform/tests/git_roundtrip.sh` green through every change.
- Do not call any identity CCSD-backed until a claim uses a CCSD-held key and the signed Superfield CLI release verifies.
- Platform is closed source and unpublished. Nothing may depend on it.
