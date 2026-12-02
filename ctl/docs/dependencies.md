# External dependencies outside Cargo

Things this repository downloads or installs that `Cargo.lock` does not pin.
Each entry names the exact version, where it is pinned, and why.

| Dependency | Version | Pinned in | Verified by | Why |
|---|---|---|---|---|
| Container test images: `alpine:3`, `docker:27-cli`, `curlimages/curl:8.17.0` | index digests | the CI node's flowd config, `oci_registry.images` and `docker_api.images` (`ctl-import-ci-lane`, 22 October 2026), and for hand runs `PINNED` in `../melt/crates/melt-runtime/src/testimages.rs` (`ci-image-hand-run-seeds-every-test-image`) | flowd's node registry fetches each digest and verifies it (`docs/technical/ci-node-oci-registry.md`) | ctl's container tests run through the docker_api proxy, which serves only allowlisted digests and cannot pull |
| Rust base image of the sandboxed-run gate image (`rust:1.97`) | 1.97, by tag | `docker/sandbox-gate.Dockerfile` (`BASE`) | nothing: the tag is mutable, and the image is a test fixture that builds no release artefact | `ctl-sandboxed-run-e2e-gate`'s agent container needs `cargo`, `git`, `curl` and `timeout`, because the gate proves that cargo reaches crates.io through the egress proxy. The same release `ci/Dockerfile` uses, so a host that has built the CI image already has the layer. Override with `--build-arg BASE=…` or `FORGE_SANDBOX_GATE_IMAGE`. |

ctl's own CI image, with its static Docker Engine and baked test images
(`ci/Dockerfile`, `ci/images.tsv`), was folded into the monorepo's CI on
22 October 2026 (`ctl-import-ci-lane`). The monorepo's CI image runs no Docker
Engine of its own: containers come from the node's daemon through the docker_api
proxy. To move a test image, resolve its tag's index digest and pin it in the
node's flowd config under both `oci_registry.images` and `docker_api.images`,
and in the hand-run list above.
