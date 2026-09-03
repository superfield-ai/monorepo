FROM rust:1.97

# The sandbox runs with the invoking host user's numeric UID/GID. Give tools
# such as ssh-keygen a passwd/group identity without baking in one host's IDs.
RUN apt-get update \
    && apt-get install -y --no-install-recommends libnss-wrapper \
    && rm -rf /var/lib/apt/lists/* \
    && ln -s /usr/lib/x86_64-linux-gnu/libnss_wrapper.so /usr/local/lib/libnss_wrapper.so
COPY ci/docker-entrypoint.sh /usr/local/bin/ci-entrypoint
RUN chmod 0755 /usr/local/bin/ci-entrypoint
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
