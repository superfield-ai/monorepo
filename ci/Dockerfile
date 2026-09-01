FROM rust:1

WORKDIR /workspace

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
RUN cargo install cargo-audit --locked

# CI runs with network access disabled. Prime Cargo's cache while building the
# project-authored image, then force every runtime Cargo invocation offline.
COPY . .
RUN cargo fetch --locked
ENV CARGO_NET_OFFLINE=true
ENTRYPOINT ["/usr/local/bin/ci-entrypoint"]
