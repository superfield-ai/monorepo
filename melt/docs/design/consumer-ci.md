# The Melt consumer CI image

Not used. Owner decision, 5 November 2026 (`docs/decisions.md`): no image is published, because the only consumer fetches melt from the private repository itself. The tooling below stays in the tree for a later consumer without that access.

Feature `consumer-melt-ci-image`. A Melt app outside the monorepo runs its forgectl CI in one image per melt release tag. The app names that image in `ci.image` of its `.forgectl.yaml`, pinned by digest.

## Why an image per tag

A Melt app's CI job runs with no network and no secrets. Its melt crates are git dependencies of the private monorepo, pinned by tag (`new.md`, Pinning). So the job cannot fetch them, and a host image build has no GitHub credential either. The image is built where the sources already are, a monorepo checkout, and it carries everything the app's gate needs.

## What the image holds

- bash, and cargo, rustfmt and clippy of the pinned rust 1.98 base, with the wasm32 target. `RUSTUP_TOOLCHAIN` names that toolchain, so an app's `channel = "stable"` needs no download.
- mikefarah yq v4, at the version `melt/ci/yq.version` pins, checked against `melt/ci/yq.sha256`.
- cargo-deny, at the version `melt/ci/cargo-deny.version` pins.
- The melt CLI built at the tag. `melt --version` prints `melt <tag> (<commit>)`, and `MELT_CI_TAG` holds the tag.
- A cargo cache: the git database and checkout of the monorepo at the tag, under the URL apps name (`https://github.com/superfield-ai/monorepo`), and every crates.io crate a scaffolded app locks. `CARGO_NET_OFFLINE=true`, so cargo never tries the network.

A melt app pinned to the tag then runs `cargo build --locked --offline` and `melt check` with no network and no credential. The image also holds the monorepo's history up to the tag, closed products included. That is why the package is private.

## The images

Copy the image of your app's melt tag into the `FROM` line of your app's `ci/Dockerfile` (see "An app's own crates"). `melt new --ci forgectl` writes it for the tag it pins, and sets `ci.image` to that Dockerfile. With no row for that tag, `melt new` writes a `FROM` that is no image reference, so the build fails on that line, and leaves `ci.image` out, so `forgectl bootstrap-ci` refuses until `--image` names one.

<!-- consumer-ci-images:begin -->

| Tag | Image |
| --- | ----- |

<!-- consumer-ci-images:end -->

`melt/ci/publish-consumer-image.sh` writes each row. A tag's row never changes. A later tag gets a row of its own.

## Building and publishing

- `melt/ci/build-consumer-image.sh <tag>` builds the image locally from a checkout that holds the tag. It stages `git archive` of the tag and a bare copy of its history, and builds `melt/ci/consumer.Dockerfile`. It pushes nothing. For a test build, `--at` takes a branch, a tag, or a commit sha.
- `melt/ci/build-consumer-image-test.sh` tests that `--at` stages the commit it names, a sha included, without running docker.
- `melt/ci/consumer-image-test.sh <image>` runs the image tests: the tools test, the offline test, and the git-cache defeat run. Its `app-crates` mode runs the app-crates test and its defeat run (see "An app's own crates").
- `melt/ci/publish-consumer-image.sh <tag>` is the owner's step. It builds, runs every test, pushes to `ghcr.io/superfield-ai/melt-ci:<tag with / as ->`, and records the registry digest in the table above. It needs `docker login ghcr.io` with write access to the org's packages. The registry choice is in `docs/decisions.md`, 2026-11-04.

Cut a melt release in this order: land its `melt/CHANGELOG.md` section with the `DEFAULT_MELT_TAG` move, push its tag `melt/vX.Y.Z` (`new.md`, Pinning), then publish its image and commit the new row. Both scripts accept `melt/vX.Y.Z` and the three legacy date tags `melt/v2026.11.03`, `.05` and `.06`, and refuse any other form (`melt/ci/release-tag-form.sh`).

## A consumer's first CI config

```sh
forgectl bootstrap-ci --include scripts/ci-gates.sh \
  --image 'dockerfile:ci/Dockerfile:.' \
  'bash scripts/ci-gates.sh'
```

The host that runs forgectl pulls the base image once, with a token that may read the org's packages. The CI job itself gets no credential.

## An app's own crates

Feature `consumer-image-app-crates-offline`. The image caches only the crates.io crates a fresh scaffold locks. An app that adds a crate, or a feature that pulls one in, fails offline by name: `no matching package named <crate> found`.

The one supported way to bring an app's own crates.io crates into a network-less CI job is the app's `ci/Dockerfile`, which `melt new --ci forgectl` writes:

1. `FROM` the consumer CI image of the app's melt tag, pinned by digest, from the table above.
2. `COPY` the workspace `Cargo.toml`, `Cargo.lock` and `crates/`.
3. `cargo fetch --locked`, with `CARGO_NET_OFFLINE=false` for that step alone, then remove the copy.

The app's `.forgectl.yaml` names it as `ci.image: 'dockerfile:ci/Dockerfile:.'`. forgectl builds it on the host, which has network, and the job runs in the result with none. crates.io is public. The Melt git source needs no credential, because the base image already caches it at the locked commit and cargo does not fetch a commit its cache holds. An app that adds a crate commits the new `Cargo.lock`. The next CI image build fetches it.

An app that moves its melt tag moves the `FROM` digest in the same commit. forgectl's `ci.prefetch` is not this route: it needs a declared `ci.sandbox` and a `CARGO_HOME` that also holds the private Melt git source.

## Database and mail tests

Feature `consumer-ci-db-tests-need-docker-api`. A CI job has no egress. So `melt_runtime::testpg` and `melt_runtime::testmail` cannot pull their pinned images from the image's own registry. They pull from the node registry instead, and only when `FORGE_OCI_REGISTRY` is set (`runtime.md`, "Test helpers"). flowd starts that registry and sets the variable only for a `docker_api` run. See [ci-node-oci-registry.md](../../../ctl/docs/technical/ci-node-oci-registry.md), "How a job with no egress reaches it". Without it a test fails with `launcher unavailable: pull ...: Dns Failed`.

An app whose tests use testpg or testmail needs three things.

1. `ci.capabilities: ['docker_api']` in its `.forgectl.yaml`.
2. `ci.oci_registry.images` in the same file, naming each image those helpers pin by the node registry's name for it: `postgres:16` and `pgvector/pgvector:pg16` for testpg, `greenmail/standalone:2.1.3` for testmail. A node that lacks one refuses the run by name before it starts.
3. A grant from the node's owner in flowd's config:

```yaml
capability_grants:
  - capability: docker_api
    step: ci
    project: <app>
```

forgectl runs CI with the trunk's `.forgectl.yaml`. So the first two must be on trunk before any feature's CI can pass. A feature branch that adds them still runs without them. The grant is a node edit, and no project file can set it.

`melt new --ci forgectl` writes the first two. It reads the names from `melt_runtime::testpg::IMAGE`, `testpg::PGVECTOR_IMAGE` and `testmail::IMAGE`, so a moved pin moves the scaffold with it. The node owner still adds the grant, and stocks each pin under `oci_registry.images` in flowd's config.

## Evidence

- The tools, offline and defeat tests run against a local build of `build-consumer-image.sh --at`, which labels a branch commit with a test tag. No image is published by the feature. The first row lands when the owner runs the publish script for the next melt tag.
- `melt-cli` unit tests (`new::tests`) check that the forgectl config names the recorded image for its tag, that the table holds only digest-pinned images of melt tags, and that `melt --version` names the tag.
- `new::tests::the_ci_dockerfile_is_from_the_recorded_image_and_fetches_the_lock` and `forgectl_mode_scaffolds_the_recorded_image_of_its_pin` check that `ci/Dockerfile` is FROM the recorded image by digest and runs `cargo fetch --locked`, and that `.forgectl.yaml` names it.
- `consumer-image-test.sh <image> app-crates` scaffolds an app in the image, adds tokio's `signal` feature, builds the app's `ci/Dockerfile` and runs `cargo build --locked --offline` in it with `--network none`. Its defeat run drops the fetch step and must fail on `signal-hook-registry`.
- `new::tests::forgectl_mode_scaffolds_docker_api_and_the_test_service_images` checks that the scaffold asks for `docker_api` and lists the node names of the testpg and testmail pins.
