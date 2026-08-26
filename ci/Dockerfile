FROM rust:1

WORKDIR /workspace

# CI runs with network access disabled. Prime Cargo's cache while building the
# project-authored image, then force every runtime Cargo invocation offline.
COPY . .
RUN cargo fetch --locked
ENV CARGO_NET_OFFLINE=true
