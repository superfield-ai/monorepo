# The Melt consumer CI image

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

Copy the image of your app's melt tag into `ci.image`. `melt new --ci forgectl` writes it for the tag it pins. With no row for that tag, `melt new` warns and leaves `ci.image` out, and `forgectl bootstrap-ci` refuses until `--image` names one.

<!-- consumer-ci-images:begin -->

| Tag | Image |
| --- | ----- |

<!-- consumer-ci-images:end -->

`melt/ci/publish-consumer-image.sh` writes each row. A tag's row never changes. A later tag gets a row of its own.

## Building and publishing

- `melt/ci/build-consumer-image.sh <tag>` builds the image locally from a checkout that holds the tag. It stages `git archive` of the tag and a bare clone of its history, and builds `melt/ci/consumer.Dockerfile`. It pushes nothing.
- `melt/ci/consumer-image-test.sh <image>` runs the image tests: the tools test, the offline test, and the git-cache defeat run.
- `melt/ci/publish-consumer-image.sh <tag>` is the owner's step. It builds, runs every test, pushes to `ghcr.io/superfield-ai/melt-ci:<tag with / as ->`, and records the registry digest in the table above. It needs `docker login ghcr.io` with write access to the org's packages. The registry choice is in `docs/decisions.md`, 2026-11-04.

Cut a melt release in this order: tag it (`new.md`, Pinning), publish its image, then commit the new row with the `DEFAULT_MELT_TAG` move.

## A consumer's first CI config

```sh
forgectl bootstrap-ci --include scripts/ci-gates.sh \
  --image 'ghcr.io/superfield-ai/melt-ci@sha256:<digest from the table>' \
  'bash scripts/ci-gates.sh'
```

The host that runs forgectl pulls the image once, with a token that may read the org's packages. The CI job itself gets no credential.

## Evidence

- The tools, offline and defeat tests run against a local build of `build-consumer-image.sh --at`, which labels a branch commit with a test tag. No image is published by the feature. The first row lands when the owner runs the publish script for the next melt tag.
- `melt-cli` unit tests (`new::tests`) check that the forgectl config names the recorded image for its tag, that the table holds only digest-pinned images of melt tags, and that `melt --version` names the tag.
