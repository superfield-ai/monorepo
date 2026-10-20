FROM rust:1.97

# The sandbox runs with the invoking host user's numeric UID/GID. Give tools
# such as ssh-keygen a passwd/group identity without baking in one host's IDs.
RUN apt-get update \
    && apt-get install -y --no-install-recommends libnss-wrapper \
    && rm -rf /var/lib/apt/lists/* \
    && ln -s /usr/lib/x86_64-linux-gnu/libnss_wrapper.so /usr/local/lib/libnss_wrapper.so
# This project has chosen Docker as its own CI's process-isolation tool
# (`sandbox-docker-in-docker`), so this image — and only this image;
# `forge_sandbox` itself never installs or starts a container engine on any
# caller's behalf — carries a real `dockerd`/`docker` so
# `ci/docker-entrypoint.sh` can bootstrap an inner, isolated daemon whenever
# `forge_core::SandboxConfig::nested_containers` was granted for this run.
# `iptables` is dockerd's own bridge-networking dependency.
#
# `ci-docker-test-lane`: Debian's docker.io is 26.1.5, and the docker API
# proxy refuses any daemon before docker 28 (isolated internal networks need
# `com.docker.network.bridge.gateway_mode_ipv4=isolated`, new in 28). So the
# engine comes from Docker's static release at an exact version, and the
# tarball is refused unless its sha256 matches the one written here.
# Recorded in docs/dependencies.md.
ARG DOCKER_VERSION=28.5.2
ARG DOCKER_SHA256=ea90cfd12e1eeb12aa1c971741adb8bd4ed88e2a574eaac13f5029a1dbc6300d
# `agent-container-reaps-zombies`: `forge_sandbox::docker_argv` puts `--init`
# on every confined container, so this image's inner dockerd needs the
# `docker-init` (tini) binary the static tarball ships beside `dockerd`.
# Asserted here, at build time, rather than leaving every CI run to fail on a
# tarball that stopped carrying it.
RUN apt-get update \
    && apt-get install -y --no-install-recommends iptables ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && curl -fsSL -o /tmp/docker.tgz \
        "https://download.docker.com/linux/static/stable/x86_64/docker-${DOCKER_VERSION}.tgz" \
    && echo "${DOCKER_SHA256}  /tmp/docker.tgz" | sha256sum -c - \
    && tar -xzf /tmp/docker.tgz --strip-components=1 -C /usr/local/bin \
    && rm /tmp/docker.tgz \
    && dockerd --version && docker --version \
    && docker-init --version
# `ci-skipped-tests-run-in-ci`: the images the suite's container tests run
# (alpine:3, docker:27-cli, curlimages/curl:8.17.0), fetched here by their
# pinned digests and verified byte for byte into a forge-oci store. The run
# serves them to its inner dockerd with ci/stock-images.sh, so those tests
# run in CI instead of skipping, and the run fetches no image itself. jq
# reads the manifests here and in ci/fetch-images.sh's tests.
COPY ci/images.tsv ci/fetch-images.sh /usr/local/share/forge/ci-images/
RUN apt-get update \
    && apt-get install -y --no-install-recommends jq \
    && rm -rf /var/lib/apt/lists/* \
    && /usr/local/share/forge/ci-images/fetch-images.sh \
        /usr/local/share/forge/ci-images/images.tsv /usr/local/share/forge/ci-images/store \
    && chmod -R a+rX /usr/local/share/forge/ci-images
COPY ci/docker-entrypoint.sh /usr/local/bin/ci-entrypoint
COPY ci/restore-ownership.sh /usr/local/bin/ci-restore-ownership
# `rust-efficient-build-defaults`: the measured Rust build settings. The
# entrypoint installs them as $CARGO_HOME/config.toml for a project that has
# none of its own, unless FORGE_RUST_DEFAULTS=0.
COPY ci/rust-defaults.config.toml /usr/local/share/forge/rust-defaults.config.toml
RUN chmod 0755 /usr/local/bin/ci-entrypoint /usr/local/bin/ci-restore-ownership
# `ci-container-drops-root`: this image's own suite has tests that must run
# as root inside the container (crates/flowd/tests/protected_install_*.rs
# create system users), so the CI command keeps root and the entrypoint
# gives every root-owned file in /workspace and the cache mounts back to the
# caller on exit. An image without such tests leaves this unset and the
# entrypoint drops to the caller's uid before the command starts.
ENV FORGE_CI_KEEP_ROOT=1
# `eng-plan-tests` added `cargo fmt --all -- --check` and `cargo clippy` to
# the real recorded CI gate (`.forgectl.yaml`'s `ci.command`) so either
# regressing can no longer merge clean — but `rust:1.97`'s toolchain does not
# install `rustfmt`/`clippy` by default, only `rustc`/`cargo`, so both of
# those commands failed with "not installed for the toolchain" on every run
# through this image until this line existed. Installed for the same
# toolchain `rustc --version`/`cargo --version` already answer for.
RUN rustup component add rustfmt clippy

# `rustsec/audit-check` desugars to `cargo audit`; install that native tool in
# the image rather than pulling a marketplace Action at workflow runtime.
# The container later runs as the invoking host's arbitrary numeric uid (see
# the note above), but `cargo install` here runs as root during the image
# build and leaves new registry-cache subdirectories under /usr/local/cargo
# owned by root without world-write bits, even though the directory itself
# is world-writable -- an arbitrary uid can create new entries there but not
# write into ones cargo-audit's own fetch already created. Re-open the whole
# tree after install so a later confined `cargo fetch`/`cargo build` under
# any uid can write into it, not just create new paths under it.
RUN cargo install cargo-audit --locked \
    && chmod -R a+rwX /usr/local/cargo /usr/local/rustup

# There is deliberately no `COPY . .`/dependency-fetch step here. A layer
# placed after one always gets invalidated on every commit (this image used
# to carry exactly that, and — because building it has no route back to a
# network-denied confined run to refetch into — it stopped actually priming
# anything long before this comment was written). The source arrives as the
# per-run bind mount `forge_sandbox::docker_argv` already makes, at the same
# absolute host path, and a persistent dependency cache is a per-step bind
# mount too: see `docs/technical/universal-isolation.md`, "Per-step build
# caches."
ENTRYPOINT ["/usr/local/bin/ci-entrypoint"]
