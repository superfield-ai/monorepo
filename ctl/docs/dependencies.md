# External dependencies outside Cargo

Things this repository downloads or installs that `Cargo.lock` does not pin.
Each entry names the exact version, where it is pinned, and why.

| Dependency | Version | Pinned in | Verified by | Why |
|---|---|---|---|---|
| Docker Engine, static release (`docker`, `dockerd`, `containerd`, `runc`, `docker-proxy`, `docker-init`) | 28.5.2 | `ci/Dockerfile` (`DOCKER_VERSION`) | sha256 `ea90cfd12e1eeb12aa1c971741adb8bd4ed88e2a574eaac13f5029a1dbc6300d`, checked at build (`DOCKER_SHA256`) | The CI image's inner daemon. The docker API proxy refuses any daemon before docker 28, because isolated internal networks need `com.docker.network.bridge.gateway_mode_ipv4=isolated` (`docs/technical/ci-docker-proxy.md`). Debian's `docker.io` was 26.1.5. |
| Container test images: `alpine:3`, `docker:27-cli`, `curlimages/curl:8.17.0` | the index digests in `ci/images.tsv` | `ci/images.tsv` | every manifest and blob hashed against its digest by `ci/fetch-images.sh` at image build, and again by `forge-oci-serve` when `ci/stock-images.sh` serves them in the run | The images the suite's docker_api, egress and agent-container tests run. Baked into the CI image so those tests run in CI instead of skipping (`ci-skipped-tests-run-in-ci`). |
| Rust base image of the sandboxed-run gate image (`rust:1.97`) | 1.97, by tag | `docker/sandbox-gate.Dockerfile` (`BASE`) | nothing: the tag is mutable, and the image is a test fixture that builds no release artefact | `ctl-sandboxed-run-e2e-gate`'s agent container needs `cargo`, `git`, `curl` and `timeout`, because the gate proves that cargo reaches crates.io through the egress proxy. The same release `ci/Dockerfile` uses, so a host that has built the CI image already has the layer. Override with `--build-arg BASE=…` or `FORGE_SANDBOX_GATE_IMAGE`. |

To move the version, change both build arguments together. Download
`https://download.docker.com/linux/static/stable/x86_64/docker-<version>.tgz`,
take its sha256, and record the new row here in the same commit.

To move a test image, resolve its tag's index digest, replace the pin in
`ci/images.tsv`, and rebuild the CI image. A test that inspects for a new
image by name needs a row there too.
